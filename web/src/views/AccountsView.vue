<script setup lang="ts">
/**
 * Telegram 账号集中管理视图。
 *
 * 覆盖协议号/StringSession/tdata 批量导入、主号手机号登录、批量登录与双向检测、
 * 批量代理分配与测速、已加群查看与静音归档，以及活跃设备与两步验证安全管理。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  Activity,
  ArrowUpRight,
  CheckCircle2,
  ChevronDown,
  Copy,
  Download,
  Eraser,
  FolderOpen,
  Globe,
  KeyRound,
  LifeBuoy,
  MessageSquare,
  Pencil,
  Phone,
  RefreshCw,
  Search,
  ShieldAlert,
  ShieldCheck,
  SlidersHorizontal,
  Tag,
  Trash2,
  Upload,
  Users,
  VolumeX,
  X,
} from 'lucide-vue-next'
import {
  accountLabel,
  accountRoleTypeMeta,
  api,
  computeAccountHealthScore,
  computeActiveProxyDensity,
  connectionLabel,
  isAccountRestricted,
  isAccountTempRestricted,
  isAccountUnavailable,
  resolveAccountProxyEndpointKey,
  statusBadgeClass,
  type AccountConnection,
  type AccountDailyQuotaSummary,
  type AccountRecord,
  type BatchProxyResultRow,
  type ProxyTestResult,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import EntityAvatar from '../components/EntityAvatar.vue'
import AccountImportModal from '../components/accounts/AccountImportModal.vue'
import AccountSecurityModal from '../components/accounts/AccountSecurityModal.vue'
import AccountTagsModal from '../components/accounts/AccountTagsModal.vue'
import BatchProxyModal from '../components/accounts/BatchProxyModal.vue'
import BatchSecurityModal from '../components/accounts/BatchSecurityModal.vue'
import JoinedGroupsModal from '../components/accounts/JoinedGroupsModal.vue'
import PhoneLoginModal from '../components/accounts/PhoneLoginModal.vue'
import ProxyPoolModal from '../components/accounts/ProxyPoolModal.vue'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshAccountRoles, refreshPresets, refreshSchedules, store, toast } from '../stores/app'

const emit = defineEmits<{
  (e: 'open-history', accountId: string): void
  (e: 'navigate', tab: string): void
}>()

const showExportMenu = ref(false)
const showToolsMenu = ref(false)
const openRowMenuAccountId = ref<string | null>(null)
const rowMenuPos = ref<{ top: number; right: number; openUp: boolean }>({
  top: 0,
  right: 24,
  openUp: false,
})

function toggleAccountRowMenu(accountId: string, ev: MouseEvent) {
  if (openRowMenuAccountId.value === accountId) {
    openRowMenuAccountId.value = null
    return
  }
  const el = ev.currentTarget as HTMLElement | null
  if (el) {
    const rect = el.getBoundingClientRect()
    const spaceBelow = window.innerHeight - rect.bottom
    const openUp = spaceBelow < 240 && rect.top > 240
    rowMenuPos.value = {
      top: openUp ? rect.top - 6 : rect.bottom + 6,
      right: Math.max(12, window.innerWidth - rect.right),
      openUp,
    }
  }
  openRowMenuAccountId.value = accountId
}
const showHandoffMenu = ref(false)

// 777000 官方登录验证码直读弹窗
const otpAccount = ref<AccountRecord | null>(null)
const otpLoading = ref(false)
const otpError = ref('')
const otpData = ref<{
  latest_code: string | null
  latest_date: string | null
  messages: { id: number; date: string; date_ts: number; code: string | null; text: string }[]
} | null>(null)
let otpReqSeq = 0
let isUnmounted = false

async function openAccountOtp(a: AccountRecord) {
  otpAccount.value = a
  await fetchOtpForAccount(a)
}

async function fetchOtpForAccount(a: AccountRecord) {
  const seq = ++otpReqSeq
  otpLoading.value = true
  otpError.value = ''
  try {
    const res = await api.getAccountOtp(a.id, 5)
    if (isUnmounted || seq !== otpReqSeq) return
    otpData.value = {
      latest_code: res.latest_code,
      latest_date: res.latest_date,
      messages: res.messages || [],
    }
  } catch (e: any) {
    if (isUnmounted || seq !== otpReqSeq) return
    otpError.value = e?.message || '读取 777000 官方验证码失败'
  } finally {
    if (!isUnmounted && seq === otpReqSeq) otpLoading.value = false
  }
}

function closeAccountOtp() {
  otpReqSeq++
  otpLoading.value = false
  otpAccount.value = null
  otpData.value = null
  otpError.value = ''
}

function handoffSelectedTo(
  target:
    | 'warmup'
    | 'profile'
    | 'join'
    | 'auto_reply'
    | 'direct_list'
    | 'direct_batch'
    | 'phone_resolve'
    | 'invite_group'
    | 'roles',
) {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选至少一个账号', 'info')
  showHandoffMenu.value = false
  if (target === 'roles') {
    store.rolesDraftAccountIds = ids
    emit('navigate', 'roles')
    return
  }
  if (target === 'phone_resolve') {
    store.phoneResolveDraftAccountIds = ids
    store.phoneInviteOpenTab = 'resolve'
    toast(`已带入 ${ids.length} 个账号至「手机号转 TG UID」查号池`, 'success')
    emit('navigate', 'phone_invite')
    return
  }
  if (target === 'invite_group') {
    store.inviteGroupDraftAccountIds = ids
    store.phoneInviteOpenTab = 'invite'
    toast(`已带入 ${ids.length} 个账号至「批量拉人进群」操作号池`, 'success')
    emit('navigate', 'phone_invite')
    return
  }
  store.preselectedAccounts = { target, ids }
  if (target === 'warmup') store.warmupOpenTab = 'warmup'
  else if (target === 'join') store.joinOpenTab = 'join'
  else if (target === 'auto_reply') store.autoReplyOpenTab = 'rules'
  emit('navigate', target)
}

useEscapeKey(
  () =>
    Boolean(
      openRowMenuAccountId.value ||
        showToolsMenu.value ||
        showExportMenu.value ||
        showHandoffMenu.value ||
        otpAccount.value ||
        exportedStringData.value ||
        showCleanDialogs.value ||
        showSpamAppeal.value ||
        showBatchTest.value ||
        restrictionAccount.value ||
        connAccount.value ||
        remarkAccount.value ||
        showBatchRemark.value,
    ),
  () => {
    if (openRowMenuAccountId.value) openRowMenuAccountId.value = null
    else if (showToolsMenu.value) showToolsMenu.value = false
    else if (showExportMenu.value) showExportMenu.value = false
    else if (showHandoffMenu.value) showHandoffMenu.value = false
    else if (otpAccount.value) closeAccountOtp()
    else if (exportedStringData.value) exportedStringData.value = null
    else if (showCleanDialogs.value && !startingClean.value) showCleanDialogs.value = false
    else if (showSpamAppeal.value && !startingAppeal.value) showSpamAppeal.value = false
    else if (showBatchTest.value && !batchTesting.value) showBatchTest.value = false
    else if (restrictionAccount.value) restrictionAccountId.value = null
    else if (connAccount.value && !savingConn.value && !connTesting.value) connAccount.value = null
    else if (remarkAccount.value && !savingRemark.value) remarkAccount.value = null
    else if (showBatchRemark.value && !batchRemarkBusy.value) showBatchRemark.value = false
  },
)

const search = ref('')
const statusFilter = ref<
  | 'all'
  | 'valid'
  | 'restricted'
  | 'invalid'
  | 'unchecked'
  | 'low_health'
  | 'role_conflict'
  | 'crowded_proxy'
  | 'quota_high'
  | 'quota_exhausted'
>('all')
const roleFilter = ref<'' | 'inviter' | 'engager' | 'collector' | '__unassigned__'>('')
const sortBy = ref<'default' | 'health_asc' | 'health_desc' | 'warmup_desc' | 'quota_desc'>('default')
const tagFilter = ref('')
const proxyHostFilter = ref('')
const checkConcurrency = ref<number>(3)
const page = ref(1)
const pageSize = ref(10)
const selectedIds = ref<Set<string>>(new Set())
const exporting = ref(false)
const batchRefreshingGroups = ref(false)
const startingCheck = ref(false)
const deletingAccounts = ref(false)
const savingRemark = ref(false)
const savingConn = ref(false)

/** 解析账号生效的代理出口键（含独立代理与全局代理，与后端过载 IP 同口径）。 */
function proxyEndpointKey(a: AccountRecord): string {
  return resolveAccountProxyEndpointKey(a.connection, store.settings)
}

const proxyDensityMap = computed(() =>
  computeActiveProxyDensity(store.accounts, store.settings),
)

const roleConflictByAccountId = computed(() => {
  const m = new Map<string, { severity: string; reason: string }>()
  for (const c of store.roleConflicts || []) {
    m.set(c.account_id, { severity: c.severity, reason: c.reason })
  }
  return m
})

const crowdedProxies = computed(() =>
  Array.from(proxyDensityMap.value.entries())
    .filter(([, count]) => count >= 4)
    .sort((a, b) => b[1] - a[1]),
)

const todayQuotaMap = computed(() => {
  const m = new Map<string, AccountDailyQuotaSummary>()
  for (const q of store.dashboard?.today_quotas || []) {
    m.set(q.account_id, q)
  }
  return m
})

function accountHealth(a: AccountRecord) {
  const ep = proxyEndpointKey(a)
  const shareCnt = !isAccountUnavailable(a.status) && ep ? proxyDensityMap.value.get(ep) || 0 : 0
  return computeAccountHealthScore(a, shareCnt, todayQuotaMap.value.get(a.id))
}

function exportFilteredCsv() {
  if (filtered.value.length === 0) return toast('当前筛选结果为空', 'info')
  const esc = (v: string) => {
    const raw = String(v ?? '')
    const trimmed = raw.replace(/^[ \u00a0]+/, '')
    const needsGuard =
      /^[=@\t\r\n]/.test(trimmed) || (/^[+-]/.test(trimmed) && !/^[+-]\d*$/.test(trimmed))
    const safe = needsGuard ? `'${raw}` : raw
    return `"${safe.replace(/"/g, '""')}"`
  }
  const rows = [
    [
      'phone',
      'name',
      'username',
      'status',
      'health_score',
      'restriction_status',
      'restriction_until',
      'warmup_runs',
      'today_quota',
      'assigned_roles',
      'tags',
      'proxy',
      'remark',
    ].join(','),
    ...filtered.value.map((a) => {
      const q = todayQuotaMap.value.get(a.id)
      const quotaStr = q
        ? `D:${q.direct_sent} B:${q.broadcast_sent} J:${q.group_joins} I:${q.group_invites || 0}`
        : 'D:0 B:0 J:0 I:0'
      const rolesStr = (store.accountRolesMap[a.id] || [])
        .map((r) => `${r.name}${r.enabled ? '' : '(停用)'}`)
        .join(' / ')
      return [
        esc(a.phone),
        esc(a.name),
        esc(a.username ? `@${a.username}` : ''),
        esc(a.status),
        esc(String(accountHealth(a).score)),
        esc(a.restriction_status || ''),
        esc(a.restriction_until || ''),
        esc(String(a.warmup_runs || 0)),
        esc(quotaStr),
        esc(rolesStr),
        esc((a.tags || []).join(' ')),
        esc(connectionLabel(a.connection)),
        esc(a.remark || ''),
      ].join(',')
    }),
  ]
  const blob = new Blob(['\uFEFF' + rows.join('\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = `tg-accounts-${Date.now()}.csv`
  document.body.appendChild(link)
  link.click()
  link.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

// Import modal (files/ZIP/tdata + StringSession tab)
const showImport = ref(false)

// Batch Proxy Speed Test modal
const showBatchTest = ref(false)
const batchTesting = ref(false)
const batchTestData = ref<{
  total: number
  ok_count: number
  fail_count: number
  results: BatchProxyResultRow[]
} | null>(null)

// 账号安全弹窗（活跃设备与 2FA）目标账号
const securityAccount = ref<AccountRecord | null>(null)
// 批量账号安全加固弹窗开关
const showBatchSecurity = ref(false)
// @SpamBot 一键申诉弹窗状态
const showSpamAppeal = ref(false)
const appealText = ref(
  'Hello Telegram Support, I believe my account was limited by mistake. I only communicate with consenting contacts and follow Telegram Terms of Service. Please review and lift the restriction. Thank you!',
)
const appealInterval = ref(5)
const startingAppeal = ref(false)

// 批量清理历史私聊会话弹窗状态（号商回收/换手清痕）
const showCleanDialogs = ref(false)
const cleanScope = ref<'deleted_users' | 'bots_only' | 'private_all'>('deleted_users')
const cleanRevoke = ref(false)
const cleanMaxPerAccount = ref(100)
const startingClean = ref(false)

async function submitSpamAppeal() {
  if (startingAppeal.value || deletingAccounts.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) {
    showSpamAppeal.value = false
    return toast('请先勾选需要申诉的账号', 'error')
  }
  const rawIv = appealInterval.value as number | string
  const parsedIv = rawIv === '' || rawIv === null || rawIv === undefined ? NaN : Number(rawIv)
  if (!Number.isFinite(parsedIv) || !Number.isInteger(parsedIv) || parsedIv < 1 || parsedIv > 300) {
    return toast('账号间切换间隔需为 1–300 之间的整数（秒）', 'error')
  }
  startingAppeal.value = true
  try {
    const task = await api.startSpamAppealTask({
      account_ids: ids,
      appeal_text: appealText.value.trim() || undefined,
      interval: parsedIv,
    })
    if (isUnmounted) return
    showSpamAppeal.value = false
    toast(`已启动 @SpamBot 批量自动申诉任务（${ids.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动申诉任务失败', 'error')
  } finally {
    if (!isUnmounted) startingAppeal.value = false
  }
}

async function submitCleanDialogs() {
  if (startingClean.value || deletingAccounts.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) {
    showCleanDialogs.value = false
    return toast('请先勾选需要清理会话的账号', 'error')
  }
  const rawLimit = cleanMaxPerAccount.value as number | string
  const parsedLimit =
    rawLimit === '' || rawLimit === null || rawLimit === undefined ? NaN : Number(rawLimit)
  if (!Number.isFinite(parsedLimit) || !Number.isInteger(parsedLimit) || parsedLimit < 1 || parsedLimit > 500) {
    return toast('单账号最多清理会话数需为 1–500 之间的整数', 'error')
  }
  const cleanLimit = parsedLimit
  const scopeLabel =
    cleanScope.value === 'deleted_users'
      ? '已注销账号 (Deleted Account)'
      : cleanScope.value === 'bots_only'
        ? '机器人会话 (排除 @SpamBot)'
        : '全部普通私聊会话'
  startingClean.value = true
  try {
    const ok = await askConfirm({
      title: '确认启动批量清理历史会话',
      message: `将对 ${ids.length} 个账号清理「${scopeLabel}」（单号上限 ${cleanLimit} 个，${cleanRevoke.value ? '双向删除对方记录' : '仅删除本号侧会话'}）。\n系统内置白名单将永久保护 Telegram 777000 官方通知、@SpamBot 及 Saved Messages。`,
      confirmText: '开始清理',
      danger: cleanScope.value === 'private_all',
    })
    if (!ok || isUnmounted || deletingAccounts.value) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选账号均已被移除，任务已取消', 'info')
      return
    }
    const task = await api.startCleanDialogsTask({
      account_ids: liveIds,
      scope: cleanScope.value,
      revoke: cleanRevoke.value,
      max_per_account: cleanLimit,
    })
    if (isUnmounted) return
    showCleanDialogs.value = false
    toast(`已启动批量清理历史会话任务（${liveIds.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动清理任务失败', 'error')
  } finally {
    if (!isUnmounted) startingClean.value = false
  }
}
// StringSession 导出结果弹窗
const exportingString = ref(false)
const exportedStringData = ref<{
  count: number
  text: string
  items: { id: string; phone: string; remark: string; string_session: string }[]
} | null>(null)

// 手机号交互式登录弹窗开关
const showPhoneLogin = ref(false)

// 单号备注弹窗
const remarkAccount = ref<AccountRecord | null>(null)
const remarkDraft = ref('')

// 批量备注弹窗
const showBatchRemark = ref(false)
const batchRemarkDraft = ref('')
const batchRemarkBusy = ref(false)

// 分组标签编辑弹窗（支持单号编辑、批量追加/覆盖/移除/流转及全库标签治理）
const showTagModal = ref(false)
const tagTargetAccount = ref<AccountRecord | null>(null)
const tagModalInitialTab = ref<'batch' | 'manage'>('batch')

const allTagsWithCounts = computed(() => {
  const counts = new Map<string, number>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      counts.set(t, (counts.get(t) || 0) + 1)
    }
  }
  return Array.from(counts.entries())
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([tag, count]) => ({ tag, count }))
})

function openSingleTags(a: AccountRecord) {
  tagTargetAccount.value = a
  tagModalInitialTab.value = 'batch'
  showTagModal.value = true
}

function openBatchTags() {
  tagTargetAccount.value = null
  tagModalInitialTab.value = selectedIds.value.size > 0 ? 'batch' : 'manage'
  showTagModal.value = true
}

function openManageTags() {
  tagTargetAccount.value = null
  tagModalInitialTab.value = 'manage'
  showTagModal.value = true
}

function handleTagManaged(payload: { action: 'rename' | 'delete'; fromTag: string; toTag: string }) {
  if (tagFilter.value && tagFilter.value.toLowerCase() === payload.fromTag.toLowerCase()) {
    tagFilter.value = payload.action === 'rename' ? payload.toTag : ''
    page.value = 1
  }
}

// 批量代理弹窗与持久化代理资产池开关
const showBatchProxy = ref(false)
const showProxyPool = ref(false)

// Connection modal
const connAccount = ref<AccountRecord | null>(null)
const connDraft = ref<AccountConnection>({
  mode: 'global',
  proxy_type: 'socks5',
  addr: '',
  port: 1080,
  username: '',
  password: '',
  password_required: false,
})
const connTesting = ref(false)
const connTestResult = ref<ProxyTestResult | null>(null)
let connTestSeq = 0

watch(
  connDraft,
  () => {
    connTestSeq += 1
    connTesting.value = false
    connTestResult.value = null
  },
  { deep: true },
)

// Restriction raw modal (按 ID 实时映射 store.accounts，SSE 更新自动同步且删除时自动关闭)
const restrictionAccountId = ref<string | null>(null)
const restrictionAccount = computed<AccountRecord | null>(() => {
  if (!restrictionAccountId.value) return null
  return store.accounts.find((a) => a.id === restrictionAccountId.value) || null
})

// Joined groups & Mute/Archive modal
const joinedAccount = ref<AccountRecord | null>(null)

function accountTodayQuotaTotal(a: AccountRecord): number {
  const q = todayQuotaMap.value.get(a.id)
  if (!q) return 0
  return q.direct_sent + q.broadcast_sent + q.group_joins + (q.group_invites || 0)
}

function isAccountNewProtectedLocal(a: AccountRecord): boolean {
  const days = Number(store.settings?.new_account_protect_days || 0)
  if (days <= 0) return false
  const tagMatch = (a.tags || []).some((t) => {
    const k = t.trim().replace(/^#/, '').toLowerCase()
    return k.includes('新号') || k.includes('孵化') || k === 'new' || k === 'warmup'
  })
  if (tagMatch) return true
  if (a.created_at) {
    const ms = new Date(a.created_at.replace(' ', 'T')).getTime()
    if (Number.isFinite(ms)) {
      const ageDays = (Date.now() - ms) / 86_400_000
      if (ageDays >= 0 && ageDays < days) return true
    }
  }
  return false
}

function effectiveDailyCapForAccount(globalCap: number, newProtected: boolean): number {
  if (!globalCap || globalCap <= 0) return 0
  if (!newProtected) return globalCap
  const pct = Math.max(10, Math.min(100, Number(store.settings?.new_account_quota_percent || 40)))
  return Math.max(1, Math.floor((globalCap * pct) / 100))
}

function accountQuotaCapState(a: AccountRecord): {
  chips: { key: string; label: string; used: number; limit: number; full: boolean }[]
  exhausted: boolean
  newProtected: boolean
} {
  const q = todayQuotaMap.value.get(a.id)
  const newProtected = isAccountNewProtectedLocal(a)
  const defs: { key: string; label: string; used: number; cap: number }[] = [
    { key: 'direct', label: '私', used: q?.direct_sent || 0, cap: Number(store.settings?.global_daily_direct_limit || 0) },
    { key: 'broadcast', label: '群', used: q?.broadcast_sent || 0, cap: Number(store.settings?.global_daily_broadcast_limit || 0) },
    { key: 'join', label: '加', used: q?.group_joins || 0, cap: Number(store.settings?.global_daily_join_limit || 0) },
    { key: 'invite', label: '拉', used: q?.group_invites || 0, cap: Number(store.settings?.global_daily_invite_limit || 0) },
  ]
  const chips: { key: string; label: string; used: number; limit: number; full: boolean }[] = []
  let exhausted = false
  for (const d of defs) {
    const eff = effectiveDailyCapForAccount(d.cap, newProtected)
    const full = eff > 0 && d.used >= eff
    if (full) exhausted = true
    if (d.used > 0 || full) {
      chips.push({ key: d.key, label: d.label, used: d.used, limit: eff, full })
    }
  }
  return { chips, exhausted, newProtected }
}

const quotaExhaustedCount = computed(
  () =>
    store.accounts.filter(
      (a) => !isAccountUnavailable(a.status) && accountQuotaCapState(a).exhausted,
    ).length,
)

const hasActiveFilters = computed(
  () =>
    Boolean(search.value.trim()) ||
    statusFilter.value !== 'all' ||
    Boolean(roleFilter.value) ||
    Boolean(tagFilter.value) ||
    Boolean(proxyHostFilter.value) ||
    sortBy.value !== 'default',
)

function resetFilters() {
  search.value = ''
  statusFilter.value = 'all'
  roleFilter.value = ''
  tagFilter.value = ''
  proxyHostFilter.value = ''
  sortBy.value = 'default'
  page.value = 1
}

const proxyPoolInitialSearch = ref('')

function consumePresetFilter() {
  const preset = store.accountsPresetFilter
  if (!preset) return
  store.accountsPresetFilter = null
  search.value = preset.search ?? ''
  statusFilter.value = preset.status ?? 'all'
  tagFilter.value = preset.tag ?? ''
  proxyHostFilter.value = preset.proxyHost ? preset.proxyHost.trim() : ''
  sortBy.value = preset.sortBy ?? 'default'
  page.value = 1
  if (preset.openProxyPool) {
    proxyPoolInitialSearch.value = preset.proxyPoolSearch?.trim() || ''
    showProxyPool.value = true
  }
}

onMounted(() => {
  consumePresetFilter()
})

onBeforeUnmount(() => {
  isUnmounted = true
  otpReqSeq += 1
  connTestSeq += 1
})

watch(
  () => store.accountsPresetFilter,
  (val) => {
    if (val) consumePresetFilter()
  },
)

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  const list = store.accounts.filter((a) => {
    if (statusFilter.value === 'valid' && a.status !== '可用') return false
    if (
      statusFilter.value === 'restricted' &&
      !isAccountRestricted(a.restriction_status)
    )
      return false
    if (
      statusFilter.value === 'invalid' &&
      !['登录失效', '疑似冻结', '连接失败', '检测失败', '连接超时'].includes(a.status)
    )
      return false
    if (statusFilter.value === 'unchecked' && a.status !== '未检测') return false
    if (statusFilter.value === 'low_health' && accountHealth(a).score >= 65) return false
    if (statusFilter.value === 'role_conflict' && !roleConflictByAccountId.value.has(a.id)) {
      return false
    }
    if (statusFilter.value === 'crowded_proxy') {
      const ep = proxyEndpointKey(a)
      if (isAccountUnavailable(a.status) || !ep || (proxyDensityMap.value.get(ep) || 0) < 4) {
        return false
      }
    }
    if (statusFilter.value === 'quota_high' && accountTodayQuotaTotal(a) < 15) return false
    if (statusFilter.value === 'quota_exhausted' && !accountQuotaCapState(a).exhausted) return false
    if (tagFilter.value === '__untagged__') {
      if ((a.tags || []).length > 0) return false
    } else if (tagFilter.value) {
      if (!(a.tags || []).includes(tagFilter.value)) return false
    }
    if (roleFilter.value) {
      const roles = store.accountRolesMap[a.id] || []
      if (roleFilter.value === '__unassigned__') {
        if (roles.length > 0) return false
      } else if (!roles.some((r) => r.role_type === roleFilter.value)) {
        return false
      }
    }
    if (proxyHostFilter.value) {
      if (proxyHostFilter.value.endsWith(' (全局)')) {
        if (a.connection.mode !== 'global') return false
      } else if (proxyEndpointKey(a) !== proxyHostFilter.value) {
        return false
      }
    }
    if (!q) return true
    return (
      a.phone.toLowerCase().includes(q) ||
      a.name.toLowerCase().includes(q) ||
      a.username.toLowerCase().includes(q) ||
      a.remark.toLowerCase().includes(q) ||
      (a.tags || []).some((t) => t.toLowerCase().includes(q))
    )
  })
  if (sortBy.value === 'default') return list
  return [...list].sort((a, b) => {
    if (sortBy.value === 'health_asc') return accountHealth(a).score - accountHealth(b).score
    if (sortBy.value === 'health_desc') return accountHealth(b).score - accountHealth(a).score
    if (sortBy.value === 'warmup_desc') return (b.warmup_runs || 0) - (a.warmup_runs || 0)
    if (sortBy.value === 'quota_desc') return accountTodayQuotaTotal(b) - accountTodayQuotaTotal(a)
    return 0
  })
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
watch([page, search, statusFilter, roleFilter, tagFilter, proxyHostFilter, sortBy], () => {
  openRowMenuAccountId.value = null
})
// 删除末页账号或条件收敛时自动夹紧页码，并剔除勾选集合中已不存在的陈旧账号 ID
watch(totalPages, (tp) => {
  if (page.value > tp) page.value = tp
})
watch(
  () => store.accounts,
  (list) => {
    const valid = new Set(list.map((a) => a.id))
    if (openRowMenuAccountId.value && !valid.has(openRowMenuAccountId.value)) {
      openRowMenuAccountId.value = null
    }
    if (selectedIds.value.size > 0) {
      let changed = false
      const next = new Set<string>()
      for (const id of selectedIds.value) {
        if (valid.has(id)) next.add(id)
        else changed = true
      }
      if (changed) selectedIds.value = next
    }
    if (remarkAccount.value && !valid.has(remarkAccount.value.id)) remarkAccount.value = null
    if (connAccount.value && !valid.has(connAccount.value.id)) {
      connTestSeq += 1
      connTesting.value = false
      connTestResult.value = null
      connAccount.value = null
    }
    if (restrictionAccountId.value && !valid.has(restrictionAccountId.value)) {
      restrictionAccountId.value = null
    }
    if (joinedAccount.value && !valid.has(joinedAccount.value.id)) joinedAccount.value = null
    if (securityAccount.value && !valid.has(securityAccount.value.id)) securityAccount.value = null
    if (otpAccount.value && !valid.has(otpAccount.value.id)) closeAccountOtp()
    if (tagTargetAccount.value && !valid.has(tagTargetAccount.value.id)) {
      tagTargetAccount.value = null
      showTagModal.value = false
    }
    // 校验已激活的代理筛选是否仍然存在匹配账号
    if (proxyHostFilter.value && list.length > 0) {
      const stillMatches = proxyHostFilter.value.endsWith(' (全局)')
        ? list.some((a) => a.connection.mode === 'global')
        : list.some((a) => proxyEndpointKey(a) === proxyHostFilter.value)
      if (!stillMatches) {
        proxyHostFilter.value = ''
        page.value = 1
      }
    }
  },
)

watch(allTagsWithCounts, (tags) => {
  if (!tagFilter.value) return
  if (tagFilter.value === '__untagged__') {
    if (tags.length === 0) {
      tagFilter.value = ''
      page.value = 1
    }
    return
  }
  if (!tags.some((item) => item.tag === tagFilter.value)) {
    tagFilter.value = ''
    page.value = 1
  }
})

watch(
  () => filtered.value.length,
  (len) => {
    if (len === 0 && store.role !== 'admin') {
      showExportMenu.value = false
    }
  },
)
const pageAccounts = computed(() => {
  const start = (page.value - 1) * pageSize.value
  return filtered.value.slice(start, start + pageSize.value)
})

function toggleSelect(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

const allPageChecked = computed(
  () => pageAccounts.value.length > 0 && pageAccounts.value.every((a) => selectedIds.value.has(a.id)),
)

function togglePageAll() {
  const next = new Set(selectedIds.value)
  if (allPageChecked.value) pageAccounts.value.forEach((a) => next.delete(a.id))
  else pageAccounts.value.forEach((a) => next.add(a.id))
  selectedIds.value = next
}

function selectAllAccounts() {
  selectedIds.value = new Set(filtered.value.map((a) => a.id))
}

function selectValidAccounts() {
  const ids = store.accounts
    .filter((a) => a.status === '可用' && !isAccountRestricted(a.restriction_status))
    .map((a) => a.id)
  if (ids.length === 0) return toast('当前没有状态为「可用」且未受限的账号', 'info')
  selectedIds.value = new Set(ids)
  toast(`已勾选 ${ids.length} 个可用账号`, 'info')
}

function clearSelection() {
  selectedIds.value = new Set()
}

async function copyAccountValue(val: string, label: string) {
  if (!val) return
  try {
    await navigator.clipboard.writeText(val)
    toast(`已复制${label}：${val}`, 'info')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function copySelectedPhones() {
  const phones = store.accounts
    .filter((a) => selectedIds.value.has(a.id))
    .map((a) => a.phone)
    .filter(Boolean)
  if (phones.length === 0) return toast('请先勾选至少一个账号', 'info')
  try {
    await navigator.clipboard.writeText(phones.join('\n'))
    toast(`已复制 ${phones.length} 个已选账号手机号到剪贴板`, 'success')
  } catch {
    toast('复制失败，请检查浏览器剪贴板权限', 'error')
  }
}

async function exportZip() {
  if (exporting.value || exportingString.value || deletingAccounts.value) return
  exporting.value = true
  try {
    const ids = Array.from(selectedIds.value)
    await api.exportAccounts(ids)
    if (!isUnmounted) toast(ids.length > 0 ? `已导出 ${ids.length} 个账号备份` : '已导出全部账号备份', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出失败', 'error')
  } finally {
    if (!isUnmounted) exporting.value = false
  }
}

function openBatchProxy() {
  if (deletingAccounts.value) return
  if (selectedIds.value.size === 0) return toast('请先勾选需要配置代理的账号', 'error')
  showBatchProxy.value = true
}

function openBatchRemark() {
  if (deletingAccounts.value) return
  if (selectedIds.value.size === 0) return toast('请先勾选需要修改备注的账号', 'error')
  batchRemarkDraft.value = ''
  showBatchRemark.value = true
}

async function submitBatchRemark() {
  if (batchRemarkBusy.value || deletingAccounts.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) {
    showBatchRemark.value = false
    return toast('当前已勾选账号已清空，请重新勾选', 'info')
  }
  if (Array.from(batchRemarkDraft.value.trim()).length > 100) {
    return toast('账号备注不能超过 100 个字符', 'error')
  }
  batchRemarkBusy.value = true
  try {
    const res = await api.batchUpdateRemark(ids, batchRemarkDraft.value)
    if (isUnmounted) return
    toast(`已批量更新 ${res.updated} 个账号备注`, 'success')
    showBatchRemark.value = false
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量修改备注失败', 'error')
  } finally {
    if (!isUnmounted) batchRemarkBusy.value = false
  }
}

async function exportStringSessions() {
  if (exportingString.value || exporting.value || deletingAccounts.value) return
  exportingString.value = true
  try {
    const ids = Array.from(selectedIds.value)
    const data = await api.exportStringSessions(ids)
    if (isUnmounted) return
    exportedStringData.value = data
    toast(`已生成 ${data.count} 条 Telethon StringSession`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出 StringSession 失败', 'error')
  } finally {
    if (!isUnmounted) exportingString.value = false
  }
}

async function copyExportedStrings() {
  if (!exportedStringData.value?.text) return
  try {
    await navigator.clipboard.writeText(exportedStringData.value.text)
    toast('已复制全部 StringSession 到剪贴板', 'success')
  } catch {
    toast('复制失败，请手动全选复制', 'error')
  }
}

function downloadExportedStrings() {
  if (!exportedStringData.value?.text) return
  const blob = new Blob([exportedStringData.value.text], { type: 'text/plain;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = `tg-string-sessions-${Date.now()}.txt`
  document.body.appendChild(link)
  link.click()
  link.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

function openImportModal() {
  showImport.value = true
}

async function runBatchProxyTest() {
  if (batchTesting.value || deletingAccounts.value || batchRefreshingGroups.value) return
  const ids = Array.from(selectedIds.value)
  showBatchTest.value = true
  batchTesting.value = true
  batchTestData.value = null
  try {
    const res = await api.batchTestProxy(ids)
    if (isUnmounted) return
    batchTestData.value = res
  } catch (e: any) {
    if (isUnmounted) return
    showBatchTest.value = false
    toast(e?.message || '批量代理测速失败', 'error')
  } finally {
    if (!isUnmounted) batchTesting.value = false
  }
}

async function runBatchRefreshGroups() {
  if (batchRefreshingGroups.value || deletingAccounts.value || batchTesting.value) return
  const ids = Array.from(selectedIds.value)
  const targetCount = ids.length > 0 ? ids.length : store.accounts.length
  if (targetCount === 0) return toast('当前没有可刷新群组的账号', 'info')
  batchRefreshingGroups.value = true
  try {
    const res = await api.batchRefreshGroups(ids)
    if (isUnmounted) return
    const okList = res.results.filter((r) => r.ok)
    const failCount = res.results.length - okList.length
    const totalGroups = okList.reduce((acc, r) => acc + (r.count || 0), 0)
    toast(
      `已刷新 ${res.results.length} 个账号已加群缓存：成功 ${okList.length}（共 ${totalGroups} 个群组/频道）${
        failCount > 0 ? `，失败 ${failCount}` : ''
      }`,
      failCount > 0 && okList.length === 0 ? 'error' : 'success',
    )
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '批量刷新群组缓存失败', 'error')
  } finally {
    if (!isUnmounted) batchRefreshingGroups.value = false
  }
}

function selectFailedProxyAccounts() {
  if (!batchTestData.value) return
  const valid = new Set(store.accounts.map((a) => a.id))
  const failed = batchTestData.value.results
    .filter((r) => !r.ok && valid.has(r.account_id))
    .map((r) => r.account_id)
  if (failed.length === 0) return toast('没有可勾选的测速失败账号', 'info')
  selectedIds.value = new Set(failed)
  showBatchTest.value = false
  toast(`已勾选 ${failed.length} 个代理失效账号，可直接批量更换代理`, 'info')
}

function openSecurityModal(a: AccountRecord) {
  securityAccount.value = a
}

function openPhoneLogin() {
  showPhoneLogin.value = true
}

const startingBatchMute = ref(false)
async function startBatchMuteArchive() {
  if (startingBatchMute.value || deletingAccounts.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  const exclusionsCount = store.settings?.archive_exclusions?.length ?? 0
  startingBatchMute.value = true
  try {
    const ok = await askConfirm({
      title: `批量静音归档 ${ids.length} 个账号`,
      message: `将按全局不归档白名单（当前 ${exclusionsCount} 条）并发为所选 ${ids.length} 个账号自动静音并归档其余群组与频道对话，支持随时停止与断点续跑。确认启动？`,
      confirmText: `确认启动 (${ids.length}号)`,
    })
    if (!ok || isUnmounted || deletingAccounts.value) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选账号均已被移除，批量静音归档已取消', 'info')
      return
    }
    const conc = Math.max(1, Math.min(3, Number(checkConcurrency.value) || 2))
    const task = await api.startBatchMuteArchive({
      account_ids: liveIds,
      concurrency: conc,
    })
    if (isUnmounted) return
    toast(`已启动批量静音归档任务（${liveIds.length} 号 · 并发 ${conc}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量静音归档失败', 'error')
  } finally {
    if (!isUnmounted) startingBatchMute.value = false
  }
}

async function startLoginCheck() {
  if (startingCheck.value || deletingAccounts.value || batchRefreshingGroups.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  startingCheck.value = true
  try {
    const task = await api.checkLogin(ids, undefined, checkConcurrency.value)
    if (isUnmounted) return
    toast(`已启动登录检测（${ids.length} 个账号 · 并发 ${checkConcurrency.value}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动登录检测失败', 'error')
  } finally {
    if (!isUnmounted) startingCheck.value = false
  }
}

async function startRestrictionCheck() {
  if (startingCheck.value || deletingAccounts.value || batchRefreshingGroups.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  startingCheck.value = true
  try {
    const ok = await askConfirm({
      title: '批量检测双向状态',
      message: `将使用已选的 ${ids.length} 个账号（并发 ${checkConcurrency.value} 号），分别向官方 @SpamBot 发送 /start 并解析回复原文。\n\n不会联系任何陌生人，也不会自动提交申诉。`,
      confirmText: '开始检测',
    })
    if (!ok || isUnmounted || deletingAccounts.value) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选账号均已被移除，双向检测已取消', 'info')
      return
    }
    const task = await api.checkRestrictions(liveIds, undefined, checkConcurrency.value)
    if (isUnmounted) return
    toast(`已启动双向检测（${liveIds.length} 个账号 · 并发 ${checkConcurrency.value}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动双向检测失败', 'error')
  } finally {
    if (!isUnmounted) startingCheck.value = false
  }
}

const invalidZombieAccounts = computed(() =>
  store.accounts.filter((a) => a.status === '登录失效'),
)

async function cleanupInvalidZombies() {
  if (deletingAccounts.value || batchRefreshingGroups.value) return
  const zombies = invalidZombieAccounts.value
  if (zombies.length === 0) return toast('当前没有登录失效的僵尸号', 'info')
  const snapshotIds = new Set(zombies.map((a) => a.id))
  deletingAccounts.value = true
  try {
    const ok = await askConfirm({
      title: `一键清理登录失效账号 (${zombies.length} 个)`,
      message: `将永久移除全部 ${zombies.length} 个状态为「登录失效」的僵尸号，并清理对应的 .session / .json 文件。此操作无法撤销，确认继续？`,
      confirmText: '确认清理失效号',
      danger: true,
    })
    if (!ok || isUnmounted) return
    // 确认后仅删除仍处于「登录失效」且属于原确认快照的账号，避免误删确认期间已恢复的账号
    const ids = invalidZombieAccounts.value
      .filter((a) => snapshotIds.has(a.id))
      .map((a) => a.id)
    if (ids.length === 0) {
      return toast('确认期间原失效账号已变更，本次未执行删除', 'info')
    }
    const res = await api.deleteAccounts(ids, true)
    if (isUnmounted) return
    const next = new Set(selectedIds.value)
    for (const id of ids) next.delete(id)
    selectedIds.value = next
    const notes: string[] = []
    const presetCnt = (res.updated_presets || 0) + (res.deleted_presets || 0)
    if (presetCnt > 0) notes.push(`清理 ${presetCnt} 个群发预设`)
    if ((res.cleaned_relay_presets || 0) > 0) notes.push(`精简 ${res.cleaned_relay_presets} 条搬运预设`)
    if ((res.paused_schedules || 0) > 0) notes.push(`自动暂停 ${res.paused_schedules} 条无目标计划`)
    else if ((res.updated_schedules || 0) > 0) notes.push(`更新 ${res.updated_schedules} 条计划`)
    toast(
      `已清理 ${res.deleted} 个登录失效僵尸号${notes.length > 0 ? `（${notes.join('，')}）` : ''}`,
      'success',
    )
    if (presetCnt > 0) void refreshPresets()
    if ((res.updated_schedules || 0) > 0) void refreshSchedules()
    void refreshAccountRoles()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理失效号失败', 'error')
  } finally {
    if (!isUnmounted) deletingAccounts.value = false
  }
}

async function removeSelected() {
  if (deletingAccounts.value || batchRefreshingGroups.value) return
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  deletingAccounts.value = true
  try {
    const ok = await askConfirm({
      title: '移除已选账号',
      message: `确定从系统移除勾选的 ${ids.length} 个账号，并清理服务端存储的对应 .session / .json 文件？此操作无法撤销。`,
      confirmText: '确认移除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.deleteAccounts(ids, true)
    if (isUnmounted) return
    const next = new Set(selectedIds.value)
    for (const id of ids) next.delete(id)
    selectedIds.value = next
    const notes: string[] = []
    const presetCnt = (res.updated_presets || 0) + (res.deleted_presets || 0)
    if (presetCnt > 0) notes.push(`清理 ${presetCnt} 个群发预设`)
    if ((res.cleaned_relay_presets || 0) > 0) notes.push(`精简 ${res.cleaned_relay_presets} 条搬运预设`)
    if ((res.paused_schedules || 0) > 0) notes.push(`自动暂停 ${res.paused_schedules} 条无目标计划`)
    else if ((res.updated_schedules || 0) > 0) notes.push(`更新 ${res.updated_schedules} 条计划`)
    toast(
      `已移除 ${res.deleted} 个账号${notes.length > 0 ? `（${notes.join('，')}）` : ''}`,
      'success',
    )
    if (presetCnt > 0) void refreshPresets()
    if ((res.updated_schedules || 0) > 0) void refreshSchedules()
    void refreshAccountRoles()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除账号失败', 'error')
  } finally {
    if (!isUnmounted) deletingAccounts.value = false
  }
}

function openRemark(a: AccountRecord) {
  if (deletingAccounts.value || savingRemark.value) return
  remarkAccount.value = a
  remarkDraft.value = a.remark || ''
}

async function saveRemark() {
  if (!remarkAccount.value || savingRemark.value) return
  if (Array.from(remarkDraft.value.trim()).length > 100) {
    return toast('账号备注不能超过 100 个字符', 'error')
  }
  const reqAccId = remarkAccount.value.id
  savingRemark.value = true
  try {
    await api.updateRemark(reqAccId, remarkDraft.value)
    if (isUnmounted) return
    toast('备注已更新', 'success')
    if (remarkAccount.value?.id === reqAccId) {
      remarkAccount.value = null
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新备注失败', 'error')
  } finally {
    savingRemark.value = false
  }
}

function openConnection(a: AccountRecord) {
  if (deletingAccounts.value || savingConn.value) return
  connTestSeq += 1
  connTesting.value = false
  connAccount.value = a
  connDraft.value = { ...a.connection }
  connTestResult.value = null
}

function sanitizeConnDraft(): { ok: true; payload: AccountConnection } | { ok: false; error: string } {
  const addr = String(connDraft.value.addr || '').trim()
  const rawPort = Number(connDraft.value.port)
  const username = String(connDraft.value.username || '').trim()
  const password = String(connDraft.value.password || '')
  if (connDraft.value.mode === 'proxy') {
    if (!addr) return { ok: false, error: '请填写代理服务器 IP 或域名' }
    if (addr.length > 255) return { ok: false, error: '代理地址长度不能超过 255 字节' }
    if (!Number.isInteger(rawPort) || rawPort < 1 || rawPort > 65535) {
      return { ok: false, error: '代理端口需为 1–65535 之间的整数' }
    }
    const maxCred = connDraft.value.proxy_type === 'socks5' ? 255 : 512
    if (username.length > maxCred || password.length > maxCred) {
      return { ok: false, error: `代理认证用户名或密码长度不能超过 ${maxCred} 字节` }
    }
  }
  const safePort = Number.isInteger(rawPort) && rawPort >= 1 && rawPort <= 65535 ? rawPort : 1080
  return {
    ok: true,
    payload: {
      ...connDraft.value,
      addr,
      port: safePort,
      username,
      password,
    },
  }
}

async function testAccountConn() {
  if (connTesting.value || savingConn.value || !connAccount.value) return
  const checked = sanitizeConnDraft()
  if (!checked.ok) return toast(checked.error, 'error')
  const reqAccId = connAccount.value.id
  const reqSeq = ++connTestSeq
  connTesting.value = true
  connTestResult.value = null
  try {
    const res = await api.testProxy({
      mode: checked.payload.mode,
      proxy_type: checked.payload.proxy_type,
      addr: checked.payload.addr,
      port: checked.payload.port,
      username: checked.payload.username,
      password: checked.payload.password,
    })
    if (isUnmounted || reqSeq !== connTestSeq || connAccount.value?.id !== reqAccId) return
    connTestResult.value = res
  } catch (e: any) {
    if (isUnmounted || reqSeq !== connTestSeq || connAccount.value?.id !== reqAccId) return
    connTestResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e?.message || '测速失败',
    }
  } finally {
    if (!isUnmounted && reqSeq === connTestSeq) {
      connTesting.value = false
    }
  }
}

async function saveConnection() {
  if (!connAccount.value || savingConn.value || connTesting.value) return
  const checked = sanitizeConnDraft()
  if (!checked.ok) return toast(checked.error, 'error')
  const reqAccId = connAccount.value.id
  savingConn.value = true
  try {
    await api.updateConnection(reqAccId, checked.payload)
    if (isUnmounted) return
    toast('账号连接方式已保存', 'success')
    if (connAccount.value?.id === reqAccId) {
      connAccount.value = null
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存账号连接方式失败', 'error')
  } finally {
    savingConn.value = false
  }
}

function openJoinedGroups(a: AccountRecord) {
  joinedAccount.value = a
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- Action Toolbar -->
    <div class="card space-y-3 p-4">
      <!-- 主操作条：接入账号 + 全局资产工具 + 导出菜单（去除未勾选时的灰置按钮海） -->
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="flex flex-wrap items-center gap-2">
          <button class="btn btn-primary" @click="openImportModal">
            <Upload class="h-3.5 w-3.5" />
            导入协议号 / ZIP
          </button>
          <button class="btn" @click="openPhoneLogin">
            <Phone class="h-3.5 w-3.5" />
            扫码 / 手机登录
          </button>
        </div>

        <div class="flex flex-wrap items-center gap-2">
          <button
            class="btn"
            title="管理可复用代理资产池、并发测速与坏代理一键故障迁移"
            @click="showProxyPool = true"
          >
            <Globe class="h-3.5 w-3.5 text-[var(--accent)]" />
            代理资产池
          </button>

          <!-- 收纳运维工具菜单（标签治理 / 代理测速 / 刷新群组） -->
          <div class="relative">
            <button
              type="button"
              class="btn"
              :disabled="deletingAccounts"
              @click.stop="showToolsMenu = !showToolsMenu"
            >
              <SlidersHorizontal class="h-3.5 w-3.5 text-[var(--muted)]" />
              <span>运维工具</span>
              <ChevronDown class="h-3.5 w-3.5 opacity-65" />
            </button>
            <div v-if="showToolsMenu" class="fixed inset-0 z-20" @click="showToolsMenu = false"></div>
            <div
              v-if="showToolsMenu"
              class="absolute right-0 z-30 mt-1.5 w-48 overflow-hidden rounded-[10px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="showToolsMenu = false; openBatchTags()"
              >
                <Tag class="h-3.5 w-3.5 text-[var(--muted)]" />
                <span>分组标签治理</span>
              </button>
              <button
                v-if="store.accounts.length > 0"
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="batchTesting || deletingAccounts || batchRefreshingGroups"
                @click="showToolsMenu = false; runBatchProxyTest()"
              >
                <Activity class="h-3.5 w-3.5 text-[var(--accent)]" />
                <span>全号代理测速</span>
              </button>
              <button
                v-if="store.accounts.length > 0"
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="batchRefreshingGroups || deletingAccounts || batchTesting"
                @click="showToolsMenu = false; runBatchRefreshGroups()"
              >
                <FolderOpen class="h-3.5 w-3.5 text-[var(--muted)]" :class="{ 'animate-pulse': batchRefreshingGroups }" />
                <span>{{ batchRefreshingGroups ? '同步群组中…' : '全号刷新已加群组' }}</span>
              </button>
            </div>
          </div>

          <!-- 收纳导出菜单（ZIP / StringSession / 清单 CSV） -->
          <div v-if="store.accounts.length > 0 && (store.role === 'admin' || filtered.length > 0)" class="relative">
            <button
              type="button"
              class="btn"
              :disabled="exporting || exportingString || deletingAccounts"
              @click.stop="showExportMenu = !showExportMenu"
            >
              <Download class="h-3.5 w-3.5" />
              <span>{{ exporting || exportingString ? '导出中…' : '导出' }}</span>
              <ChevronDown class="h-3.5 w-3.5 opacity-65" />
            </button>
            <div
              v-if="showExportMenu"
              class="fixed inset-0 z-20"
              @click="showExportMenu = false"
            ></div>
            <div
              v-if="showExportMenu"
              class="absolute right-0 z-30 mt-1.5 w-52 overflow-hidden rounded-[10px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <button
                v-if="store.role === 'admin'"
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] transition-colors hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="exporting || exportingString || deletingAccounts"
                @click="showExportMenu = false; exportZip()"
              >
                <Download class="h-3.5 w-3.5 text-[var(--accent)]" />
                <span>{{ selectedIds.size > 0 ? `导出已选备份 ZIP (${selectedIds.size})` : '导出全部协议号 ZIP' }}</span>
              </button>
              <button
                v-if="store.role === 'admin'"
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] transition-colors hover:bg-[var(--surface-alt)] disabled:opacity-45"
                :disabled="exporting || exportingString || deletingAccounts"
                @click="showExportMenu = false; exportStringSessions()"
              >
                <KeyRound class="h-3.5 w-3.5 text-[var(--muted)]" />
                <span>导出 StringSession</span>
              </button>
              <button
                v-if="filtered.length > 0"
                type="button"
                class="flex w-full cursor-pointer items-center gap-2 rounded-[7px] px-2.5 py-2 text-left text-[var(--ink)] transition-colors hover:bg-[var(--surface-alt)]"
                @click="showExportMenu = false; exportFilteredCsv()"
              >
                <Copy class="h-3.5 w-3.5 text-[var(--muted)]" />
                <span>导出当前筛选清单 CSV</span>
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- 勾选上下文批量操作栏（仅勾选账号后出现，高信噪比分组呈现） -->
      <div
        v-if="selectedIds.size > 0"
        class="flex flex-wrap items-center justify-between gap-2.5 rounded-[10px] border border-[var(--accent-ring)] bg-[var(--accent-soft)] px-3.5 py-2.5 text-xs"
      >
        <div class="flex flex-wrap items-center gap-2">
          <span class="font-semibold text-[var(--accent)] tabular-nums">
            已选 {{ selectedIds.size }} 个账号
          </span>
          <button
            class="btn btn-xs !bg-[var(--surface)]"
            title="将已勾选账号的手机号逐行复制到剪贴板"
            @click="copySelectedPhones"
          >
            <Copy class="h-3 w-3" />
            复制手机号
          </button>
          <button class="btn btn-ghost btn-xs" @click="clearSelection">
            取消勾选
          </button>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <AppSelect
            v-model="checkConcurrency"
            :options="[
              { value: 1, label: '体检 1并发' },
              { value: 2, label: '体检 2并发' },
              { value: 3, label: '体检 3并发' },
              { value: 5, label: '体检 5并发' },
            ]"
            size="xs"
            fit
            tabular
            title="登录检测与双向检测并发账号数"
          />
          <button class="btn btn-xs !bg-[var(--surface)]" :disabled="startingCheck || deletingAccounts || batchRefreshingGroups" @click="startLoginCheck">
            <RefreshCw class="h-3 w-3" />
            检测登录
          </button>
          <button class="btn btn-xs !bg-[var(--surface)]" :disabled="startingCheck || deletingAccounts || batchRefreshingGroups" @click="startRestrictionCheck">
            <ShieldCheck class="h-3 w-3" />
            检测双向
          </button>
          <button
            class="btn btn-xs !bg-[var(--surface)]"
            :disabled="deletingAccounts"
            title="针对双向受限账号批量向 @SpamBot 提交多步自动申诉解封"
            @click="showSpamAppeal = true"
          >
            <LifeBuoy class="h-3 w-3 text-amber-600 dark:text-amber-400" />
            SpamBot 申诉
          </button>
          <button
            class="btn btn-xs !bg-[var(--surface)]"
            :disabled="deletingAccounts"
            title="批量清理已注销死号、旧机器人或历史私聊会话"
            @click="showCleanDialogs = true"
          >
            <Eraser class="h-3 w-3" />
            清理会话
          </button>
          <button
            class="btn btn-xs !bg-[var(--surface)]"
            :disabled="deletingAccounts || startingBatchMute"
            title="按全局白名单一键为所选多个账号并发执行静音并归档"
            @click="startBatchMuteArchive"
          >
            <VolumeX class="h-3 w-3" />
            {{ startingBatchMute ? '启动中…' : '批量静音归档' }}
          </button>
          <span class="mx-0.5 hidden h-4 w-px bg-[var(--line)] sm:inline-block"></span>
          <button class="btn btn-xs !bg-[var(--surface)]" :disabled="deletingAccounts" @click="openBatchProxy">
            <Globe class="h-3 w-3" />
            批量代理
          </button>
          <button class="btn btn-xs !bg-[var(--surface)]" :disabled="deletingAccounts" @click="openBatchTags">
            <Tag class="h-3 w-3" />
            批量标签
          </button>
          <button class="btn btn-xs !bg-[var(--surface)]" :disabled="deletingAccounts" @click="openBatchRemark">
            <Pencil class="h-3 w-3" />
            批量备注
          </button>
          <button
            v-if="store.role === 'admin'"
            class="btn btn-xs !bg-[var(--surface)]"
            :disabled="deletingAccounts"
            title="批量应用隐私保护、踢出其他设备或统一设 2FA"
            @click="showBatchSecurity = true"
          >
            <ShieldCheck class="h-3 w-3 text-[var(--accent)]" />
            安全加固
          </button>
          <span class="mx-0.5 hidden h-4 w-px bg-[var(--line)] sm:inline-block"></span>
          <div class="relative">
            <button
              type="button"
              class="btn btn-xs !bg-[var(--surface)]"
              :disabled="deletingAccounts"
              title="直接将当前已勾选的这批账号带入养号、改资料、批量加群或自动回复监听"
              @click.stop="showHandoffMenu = !showHandoffMenu"
            >
              <ArrowUpRight class="h-3 w-3 text-[var(--accent)]" />
              <span>带入业务</span>
              <ChevronDown class="h-3 w-3 opacity-65" />
            </button>
            <div
              v-if="showHandoffMenu"
              class="fixed inset-0 z-20"
              @click="showHandoffMenu = false"
            ></div>
            <div
              v-if="showHandoffMenu"
              class="absolute right-0 z-30 mt-1 w-44 overflow-hidden rounded-[8px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
            >
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('warmup')"
              >
                <span>带入自动养号</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('profile')"
              >
                <span>带入批量改资料</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('join')"
              >
                <span>带入批量加群</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('auto_reply')"
              >
                <span>带入自动回复</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('direct_list')"
              >
                <span>带入名单私发号池</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('direct_batch')"
              >
                <span>带入群成员私信</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('phone_resolve')"
              >
                <span>带入手机号筛 UID</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('invite_group')"
              >
                <span>带入批量拉人进群</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--muted)]" />
              </button>
              <button
                type="button"
                class="flex w-full cursor-pointer items-center justify-between rounded-[6px] px-2.5 py-1.5 text-left font-medium text-[var(--accent)] hover:bg-[var(--surface-alt)]"
                @click="handoffSelectedTo('roles')"
              >
                <span>配置账号角色</span>
                <ArrowUpRight class="h-3 w-3 text-[var(--accent)]" />
              </button>
            </div>
          </div>
          <button class="btn btn-danger btn-xs" :disabled="deletingAccounts || batchRefreshingGroups" @click="removeSelected">
            <Trash2 class="h-3 w-3" />
            移除勾选
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2.5 border-t border-[var(--line-subtle)] pt-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="search"
              class="input !w-60 !pl-8 !pr-7"
              placeholder="搜索手机号 / 姓名 / 备注 / 标签…"
              @input="page = 1"
            />
            <button
              v-if="search"
              type="button"
              class="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="search = ''; page = 1"
            >
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <AppSelect
            v-model="statusFilter"
            :options="[
              { value: 'all', label: `全部状态 (${store.accounts.length})` },
              { value: 'valid', label: '仅看可用' },
              { value: 'low_health', label: '健康分预警 (<65)' },
              { value: 'restricted', label: '双向 / 永久受限' },
              { value: 'invalid', label: '登录失效 / 疑似冻结 / 连接失败' },
              { value: 'unchecked', label: '尚未检测' },
              { value: 'role_conflict', label: `角色职责冲突 (${store.roleConflicts.length})` },
              { value: 'crowded_proxy', label: '过密代理共用 (≥4号)' },
              { value: 'quota_high', label: '今日高配额负载 (≥15次)' },
              { value: 'quota_exhausted', label: `今日配额已触顶 (${quotaExhaustedCount})` },
            ]"
            fit
            :menu-min-width="196"
            @change="page = 1"
          />
          <AppSelect
            v-model="roleFilter"
            :options="[
              { value: '', label: '全部角色' },
              { value: 'inviter', label: '拉群专员' },
              { value: 'engager', label: '气氛活跃员' },
              { value: 'collector', label: '每日信息收集员' },
              { value: '__unassigned__', label: '未分配角色' },
            ]"
            fit
            :menu-min-width="148"
            @change="page = 1"
          />
          <AppSelect
            v-model="sortBy"
            :options="[
              { value: 'default', label: '默认排序' },
              { value: 'health_asc', label: '健康分：低 → 高（风险优先）' },
              { value: 'health_desc', label: '健康分：高 → 低' },
              { value: 'warmup_desc', label: '养号次数：高 → 低' },
              { value: 'quota_desc', label: '今日活跃配额：高 → 低' },
            ]"
            fit
            :menu-min-width="196"
            @change="page = 1"
          />
          <button
            v-if="hasActiveFilters"
            type="button"
            class="btn btn-ghost btn-xs"
            @click="resetFilters"
          >
            重置筛选
          </button>
        </div>

        <div class="flex flex-wrap items-center gap-1.5">
          <button
            v-if="invalidZombieAccounts.length > 0"
            class="btn btn-danger btn-xs"
            :disabled="deletingAccounts || batchRefreshingGroups"
            title="一键移除全部状态为「登录失效」的僵尸账号及 session 文件"
            @click="cleanupInvalidZombies"
          >
            <Trash2 class="h-3 w-3" />
            清理失效号 ({{ invalidZombieAccounts.length }})
          </button>
          <button v-if="store.accounts.length > 0" class="btn btn-xs" @click="selectValidAccounts">
            全选可用
          </button>
          <button v-if="filtered.length > 0" class="btn btn-xs" @click="selectAllAccounts">
            全选当前筛选 ({{ filtered.length }})
          </button>
        </div>
      </div>

      <!-- 同代理 IP 绑号过密风控提示条 -->
      <div
        v-if="crowdedProxies.length > 0 || proxyHostFilter"
        class="flex flex-wrap items-center gap-2 rounded-[6px] border border-amber-300/70 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
      >
        <ShieldAlert class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
        <span class="font-medium">
          {{ crowdedProxies.length > 0 ? '同代理 IP 过密告警（≥4 活跃号共用易连坐）：' : '当前代理出口筛选：' }}
        </span>
        <button
          v-for="[ep, cnt] in crowdedProxies.slice(0, 5)"
          :key="ep"
          type="button"
          class="mono cursor-pointer rounded px-1.5 py-0.5 text-[11px] transition"
          :class="
            proxyHostFilter === ep
              ? 'bg-amber-600 text-white'
              : 'bg-amber-200/70 text-amber-900 hover:bg-amber-300/80 dark:bg-amber-500/20 dark:text-amber-200'
          "
          @click="
            () => {
              proxyHostFilter = proxyHostFilter === ep ? '' : ep
              page = 1
            }
          "
        >
          {{ ep }} (×{{ cnt }})
        </button>
        <span
          v-if="proxyHostFilter && !crowdedProxies.slice(0, 5).some(([ep]) => ep === proxyHostFilter)"
          class="mono rounded bg-amber-600 px-1.5 py-0.5 text-[11px] text-white"
        >
          {{ proxyHostFilter }}
        </span>
        <button
          v-if="proxyHostFilter"
          type="button"
          class="ml-auto font-semibold underline"
          @click="
            () => {
              proxyHostFilter = ''
              page = 1
            }
          "
        >
          清除 IP 筛选
        </button>
      </div>

      <!-- 账号分组标签快捷筛选栏 -->
      <div
        v-if="allTagsWithCounts.length > 0"
        class="flex flex-wrap items-center gap-1.5 border-t border-[var(--line-subtle)] pt-2.5 text-xs"
      >
        <span class="mr-0.5 text-[11.5px] font-medium text-[var(--muted)]">分组标签：</span>
        <button
          type="button"
          class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
          :class="
            tagFilter === ''
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
          "
          @click="
            () => {
              tagFilter = ''
              page = 1
            }
          "
        >
          全部
        </button>
        <button
          v-for="item in allTagsWithCounts"
          :key="item.tag"
          type="button"
          class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
          :class="
            tagFilter === item.tag
              ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
              : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
          "
          @click="
            () => {
              tagFilter = tagFilter === item.tag ? '' : item.tag
              page = 1
            }
          "
        >
          #{{ item.tag }}
          <span class="tabular-nums opacity-75">({{ item.count }})</span>
        </button>
        <button
          type="button"
          class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11.5px] font-medium transition-colors"
          :class="
            tagFilter === '__untagged__'
              ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
              : 'bg-[var(--surface-alt)] text-[var(--muted)] hover:bg-[var(--surface-hover)]'
          "
          @click="
            () => {
              tagFilter = tagFilter === '__untagged__' ? '' : '__untagged__'
              page = 1
            }
          "
        >
          未分组
        </button>
        <button
          type="button"
          class="btn btn-ghost btn-xs ml-auto"
          title="全库重命名、合并或移除账号分组标签"
          @click="openManageTags"
        >
          <Pencil class="h-3 w-3" />
          管理标签
        </button>
      </div>
    </div>

    <!-- Accounts Table Card -->
    <div class="card overflow-hidden">
      <!-- Composed Empty State when zero accounts -->
      <div
        v-if="store.accounts.length === 0"
        class="flex flex-col items-center justify-center px-6 py-16 text-center"
      >
        <div class="flex items-center -space-x-2.5">
          <EntityAvatar kind="user" seed="acc-empty-1" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
          <EntityAvatar kind="admin" size="xl" shape="circle" class="z-10 ring-2 ring-[var(--surface)] shadow-md" />
          <EntityAvatar kind="user" seed="acc-empty-2" size="lg" shape="circle" class="ring-2 ring-[var(--surface)] shadow-sm" />
        </div>
        <h3 class="mt-4 text-[15px] font-semibold text-[var(--ink)]">还没有接入 Telegram 账号</h3>
        <p class="mt-1.5 max-w-md text-[13px] leading-relaxed text-[var(--muted)]">
          支持一次性批量上传配对的 Telethon <code class="mono text-xs">.session</code> 与
          <code class="mono text-xs">.json</code> 协议号，或直接通过手机号验证码登录主号。
        </p>
        <div class="mt-5 flex flex-wrap justify-center gap-2.5">
          <button class="btn btn-primary" @click="openImportModal">
            <Upload class="h-4 w-4" />
            批量导入协议号
          </button>
          <button class="btn" @click="openPhoneLogin">
            <Phone class="h-4 w-4" />
            扫码 / 手机登录
          </button>
        </div>
      </div>

      <template v-else>
        <div class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th class="w-11">
                  <input type="checkbox" :checked="allPageChecked" :disabled="deletingAccounts" @change="togglePageAll" />
                </th>
                <th>手机号 / 备注</th>
                <th>资料信息</th>
                <th>登录状态</th>
                <th>双向状态</th>
                <th class="whitespace-nowrap">连接方式</th>
                <th class="whitespace-nowrap text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="pageAccounts.length === 0">
                <td colspan="7" class="py-12 text-center text-xs text-[var(--muted)]">
                  <span>
                    {{ search.trim() ? `没有匹配「${search.trim()}」的账号` : '当前筛选条件下暂无符合条件的账号' }}
                  </span>
                  <button
                    v-if="hasActiveFilters"
                    type="button"
                    class="ml-2 cursor-pointer font-medium text-[var(--accent)] hover:underline"
                    @click="resetFilters"
                  >
                    重置筛选
                  </button>
                </td>
              </tr>
              <tr v-for="a in pageAccounts" :key="a.id">
                <td>
                  <input type="checkbox" :checked="selectedIds.has(a.id)" :disabled="deletingAccounts" @change="toggleSelect(a.id)" />
                </td>
                <td>
                  <div class="flex items-start gap-2.5">
                    <EntityAvatar
                      :kind="a.is_master ? 'admin' : 'user'"
                      :seed="a.id || a.phone"
                      :alt="a.name || a.phone"
                      size="md"
                      :status-dot="
                        isAccountUnavailable(a.status)
                          ? 'red'
                          : isAccountRestricted(a.restriction_status)
                            ? 'amber'
                            : a.status === '可用'
                              ? 'green'
                              : 'gray'
                      "
                      class="mt-0.5"
                    />
                    <div class="min-w-0 flex-1">
                      <div class="flex items-center gap-1.5">
                        <button
                          type="button"
                          class="mono inline-flex cursor-pointer items-center gap-1 text-[13px] font-semibold text-[var(--ink)] transition hover:text-[var(--accent)]"
                          :title="`点击复制手机号 ${a.phone}`"
                          @click="copyAccountValue(a.phone, '手机号')"
                        >
                          <span>{{ a.phone }}</span>
                          <Copy class="h-2.5 w-2.5 opacity-45" />
                        </button>
                        <span v-if="a.is_master" class="badge badge-blue">主号</span>
                      </div>
                      <button
                        class="mt-0.5 inline-flex items-center gap-1 text-[11.5px] text-[var(--muted)] hover:text-[var(--accent)]"
                        @click="openRemark(a)"
                      >
                        <span>{{ a.remark || '添加备注' }}</span>
                        <Pencil class="h-2.5 w-2.5 opacity-60" />
                      </button>
                      <div class="mt-1 flex flex-wrap items-center gap-1">
                        <button
                          v-for="tg in a.tags || []"
                          :key="tg"
                          type="button"
                          class="cursor-pointer rounded-[4px] bg-[var(--accent-soft)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)] hover:opacity-80"
                          title="点击编辑该账号分组标签"
                          @click="openSingleTags(a)"
                        >
                          #{{ tg }}
                        </button>
                        <button
                          type="button"
                          class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]"
                          title="为该账号添加或编辑标签"
                          @click="openSingleTags(a)"
                        >
                          + 标签
                        </button>
                        <button
                          v-for="rb in store.accountRolesMap[a.id] || []"
                          :key="rb.id"
                          type="button"
                          class="badge cursor-pointer !px-1.5 !py-0 !text-[10px] hover:opacity-80"
                          :class="rb.enabled ? accountRoleTypeMeta(rb.role_type).badgeClass : 'badge-gray'"
                          :title="`已分配角色「${rb.name}」（${accountRoleTypeMeta(rb.role_type).label}），点击前往账号角色矩阵管理`"
                          @click="emit('navigate', 'roles')"
                        >
                          {{ accountRoleTypeMeta(rb.role_type).label }}
                        </button>
                        <button
                          v-if="roleConflictByAccountId.get(a.id)"
                          type="button"
                          class="badge cursor-pointer !px-1.5 !py-0 !text-[10px]"
                          :class="roleConflictByAccountId.get(a.id)!.severity === 'high' ? 'badge-red' : 'badge-amber'"
                          :title="`角色风控预警：${roleConflictByAccountId.get(a.id)!.reason}`"
                          @click="emit('navigate', 'roles')"
                        >
                          角色冲突
                        </button>
                      </div>
                    </div>
                  </div>
                </td>
                <td>
                  <div class="font-medium text-[var(--ink)]">{{ a.name || '—' }}</div>
                  <div class="mono text-[11.5px] text-[var(--muted)]">
                    <button
                      v-if="a.username"
                      type="button"
                      class="inline-flex cursor-pointer items-center gap-1 transition hover:text-[var(--accent)] hover:underline"
                      :title="`点击复制 @${a.username}`"
                      @click="copyAccountValue(`@${a.username}`, '用户名')"
                    >
                      <span>@{{ a.username }}</span>
                      <Copy class="h-2.5 w-2.5 opacity-55" />
                    </button>
                    <span v-else>未设置用户名</span>
                  </div>
                  <div v-if="a.about" class="mt-0.5 max-w-xs truncate text-[11.5px] text-[var(--muted)]" :title="a.about">
                    {{ a.about }}
                  </div>
                </td>
                <td>
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="badge" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
                    <span
                      class="badge tabular-nums cursor-help"
                      :class="accountHealth(a).badgeClass"
                      :title="`综合健康分 ${accountHealth(a).score}/100（${accountHealth(a).grade}）：${accountHealth(a).reasons.join('；')}`"
                    >
                      {{ accountHealth(a).score }}分
                    </span>
                    <span
                      v-if="(a.warmup_runs || 0) > 0"
                      class="badge badge-blue tabular-nums"
                      :title="`累计成功完成自动养号 ${a.warmup_runs} 次`"
                    >
                      养号 {{ a.warmup_runs }}次
                    </span>
                  </div>
                  <div
                    v-if="accountQuotaCapState(a).chips.length > 0"
                    class="mt-1 flex flex-wrap items-center gap-1 text-[10px] tabular-nums"
                  >
                    <span
                      v-for="qc in accountQuotaCapState(a).chips"
                      :key="qc.key"
                      class="rounded px-1.5 py-0.2"
                      :class="
                        qc.full
                          ? 'bg-rose-500/15 font-semibold text-rose-700 dark:text-rose-300'
                          : 'bg-[var(--surface-alt)] text-[var(--muted)]'
                      "
                      :title="qc.limit > 0 ? `今日已用 ${qc.used} / 生效上限 ${qc.limit}${accountQuotaCapState(a).newProtected ? '（新号折算保护生效中）' : ''}` : `今日已用 ${qc.used} 次（未设全局上限）`"
                    >
                      {{ qc.label }} {{ qc.used }}<template v-if="qc.limit > 0">/{{ qc.limit }}</template><template v-if="qc.full"> 满</template>
                    </span>
                  </div>
                </td>
                <td>
                  <template v-if="a.restriction_status">
                    <button
                      class="badge cursor-pointer transition hover:opacity-80"
                      :class="statusBadgeClass(a.restriction_status)"
                      title="点击查看 @SpamBot 回复原文"
                      @click="restrictionAccountId = a.id"
                    >
                      {{ a.restriction_status }}
                    </button>
                    <div
                      v-if="isAccountTempRestricted(a.restriction_status) && a.restriction_until"
                      class="mt-1 tabular-nums text-[11px] text-amber-700 dark:text-amber-300"
                      title="预计自动解除时间（到期后后台将自动复检）"
                    >
                      解限 {{ a.restriction_until }}
                    </div>
                  </template>
                  <span v-else class="text-xs text-[var(--muted)]">尚未检测</span>
                </td>
                <td class="whitespace-nowrap">
                  <div class="inline-flex items-center gap-1">
                    <button
                      class="inline-flex max-w-[210px] items-center gap-1.5 whitespace-nowrap rounded-md px-2 py-1 text-xs font-medium text-[var(--ink-secondary)] transition hover:bg-[var(--surface-hover)] hover:text-[var(--accent)]"
                      :title="proxyEndpointKey(a) || connectionLabel(a.connection)"
                      @click="openConnection(a)"
                    >
                      <Globe class="h-3.5 w-3.5 shrink-0 text-[var(--muted)]" />
                      <span class="truncate">{{ connectionLabel(a.connection) }}</span>
                    </button>
                    <span
                      v-if="!isAccountUnavailable(a.status) && proxyEndpointKey(a) && (proxyDensityMap.get(proxyEndpointKey(a)) || 0) >= 4"
                      class="badge badge-amber tabular-nums"
                      :title="`共有 ${proxyDensityMap.get(proxyEndpointKey(a))} 个活跃账号绑定此代理节点`"
                    >
                      ×{{ proxyDensityMap.get(proxyEndpointKey(a)) }}
                    </span>
                  </div>
                </td>
                <td class="whitespace-nowrap text-right">
                  <div class="inline-flex items-center gap-1">
                    <button class="btn btn-xs" :disabled="deletingAccounts" title="查看此账号的历史消息与回复" @click="emit('open-history', a.id)">
                      <MessageSquare class="h-3 w-3" />
                      消息
                    </button>
                    <button
                      class="btn btn-xs"
                      :disabled="deletingAccounts"
                      title="一键直连读取 Telegram 777000 官方最新登录验证码"
                      @click="openAccountOtp(a)"
                    >
                      <KeyRound class="h-3 w-3 text-amber-600 dark:text-amber-400" />
                      验证码
                    </button>
                    <div class="relative">
                      <button
                        type="button"
                        class="btn btn-xs"
                        :class="openRowMenuAccountId === a.id ? 'border-[var(--accent)] bg-[var(--accent-soft)] text-[var(--accent)]' : ''"
                        :disabled="deletingAccounts"
                        @click.stop="toggleAccountRowMenu(a.id, $event)"
                      >
                        <span>管理</span>
                        <ChevronDown class="h-3 w-3 opacity-65" />
                      </button>
                      <div
                        v-if="openRowMenuAccountId === a.id"
                        class="fixed inset-0 z-30"
                        @click="openRowMenuAccountId = null"
                      ></div>
                      <div
                        v-if="openRowMenuAccountId === a.id"
                        class="fixed z-40 w-44 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-left text-xs shadow-xl"
                        :style="{
                          top: `${rowMenuPos.top}px`,
                          right: `${rowMenuPos.right}px`,
                          transform: rowMenuPos.openUp ? 'translateY(-100%)' : 'none',
                        }"
                      >
                        <button
                          type="button"
                          class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                          @click="openRowMenuAccountId = null; openJoinedGroups(a)"
                        >
                          <FolderOpen class="h-3.5 w-3.5 text-[var(--muted)]" />
                          <span>已加群组与归档</span>
                        </button>
                        <button
                          v-if="store.role === 'admin'"
                          type="button"
                          class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                          @click="openRowMenuAccountId = null; openSecurityModal(a)"
                        >
                          <ShieldCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
                          <span>安全 / 资料 / 2FA</span>
                        </button>
                        <button
                          type="button"
                          class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                          @click="openRowMenuAccountId = null; openConnection(a)"
                        >
                          <Globe class="h-3.5 w-3.5 text-[var(--muted)]" />
                          <span>配置代理连接</span>
                        </button>
                        <button
                          type="button"
                          class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                          @click="openRowMenuAccountId = null; openRemark(a)"
                        >
                          <Pencil class="h-3.5 w-3.5 text-[var(--muted)]" />
                          <span>修改运营备注</span>
                        </button>
                      </div>
                    </div>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-3 text-xs text-[var(--muted)]">
          <div class="flex flex-wrap items-center gap-2.5">
            <span class="tabular-nums">
              第 {{ page }} / {{ totalPages }} 页 · 共 {{ filtered.length }} 个账号 · 已勾选 {{ selectedIds.size }} 个
            </span>
            <AppSelect
              v-model="pageSize"
              :options="[
                { value: 10, label: '10 条/页' },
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
          <div class="flex gap-1.5">
            <button class="btn btn-xs" :disabled="page <= 1" @click="page--">上一页</button>
            <button class="btn btn-xs" :disabled="page >= totalPages" @click="page++">下一页</button>
          </div>
        </div>
      </template>
    </div>

    <!-- 协议号 / tdata / StringSession 导入弹窗 -->
    <AccountImportModal :open="showImport" @close="showImport = false" />

    <!-- 手机号登录主号弹窗 -->
    <PhoneLoginModal :open="showPhoneLogin" @close="showPhoneLogin = false" />

    <!-- 批量代理配置弹窗 -->
    <BatchProxyModal
      :open="showBatchProxy"
      :account-ids="Array.from(selectedIds)"
      @close="showBatchProxy = false"
    />

    <!-- 持久化代理资产池与坏代理故障切换弹窗 -->
    <ProxyPoolModal
      :open="showProxyPool"
      :selected-account-ids="Array.from(selectedIds)"
      :initial-search="proxyPoolInitialSearch"
      @close="showProxyPool = false; proxyPoolInitialSearch = ''"
      @filter-proxy="
        (ep) => {
          showProxyPool = false
          proxyHostFilter = ep
          page = 1
        }
      "
    />

    <!-- Batch Remark Modal -->
    <div v-if="showBatchRemark" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!batchRemarkBusy && (showBatchRemark = false)">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">批量修改备注（已选 {{ selectedIds.size }} 个账号）</h3>
        <input
          v-model="batchRemarkDraft"
          maxlength="100"
          :disabled="batchRemarkBusy"
          class="input mt-3.5"
          placeholder="留空可批量清空备注（最多 100 字）"
          @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitBatchRemark() } }"
        />
        <div class="mt-5 flex justify-end gap-2">
          <button class="btn" :disabled="batchRemarkBusy" @click="showBatchRemark = false">取消</button>
          <button class="btn btn-primary" :disabled="batchRemarkBusy || selectedIds.size === 0" @click="submitBatchRemark">
            {{ batchRemarkBusy ? '保存中…' : '保存备注' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Remark Modal -->
    <div v-if="remarkAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!savingRemark && (remarkAccount = null)">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">修改备注 · <span class="mono">{{ remarkAccount.phone }}</span></h3>
        <input v-model="remarkDraft" maxlength="100" :disabled="savingRemark" class="input mt-3.5" placeholder="留空可清除备注（最多 100 字）" @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); saveRemark() } }" />
        <div class="mt-5 flex justify-end gap-2">
          <button class="btn" :disabled="savingRemark" @click="remarkAccount = null">取消</button>
          <button class="btn btn-primary" :disabled="savingRemark" @click="saveRemark">
            {{ savingRemark ? '保存中…' : '保存' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 777000 官方验证码直读弹窗 -->
    <div v-if="otpAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="closeAccountOtp">
      <div class="modal-panel w-full max-w-lg space-y-4 p-6">
        <div class="flex items-start justify-between gap-2">
          <div>
            <h3 class="flex items-center gap-1.5 text-[15px] font-semibold text-[var(--ink)]">
              <KeyRound class="h-4 w-4 text-amber-600 dark:text-amber-400" />
              <span>777000 官方登录验证码</span>
            </h3>
            <p class="mono mt-0.5 text-xs text-[var(--muted)]">{{ accountLabel(otpAccount) }}</p>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="otpLoading"
              @click="otpAccount && fetchOtpForAccount(otpAccount)"
            >
              <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': otpLoading }" />
              {{ otpLoading ? '读取中…' : '重新拉取' }}
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="closeAccountOtp">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div v-if="otpLoading && !otpData" class="py-10 text-center text-xs text-[var(--muted)]">
          正在连接 Telegram 读取 777000 最新官方通知…
        </div>
        <div v-else-if="otpError" class="rounded-[6px] border border-rose-300/70 bg-rose-50/70 px-3.5 py-3 text-xs text-rose-700 dark:border-rose-500/35 dark:bg-rose-500/10 dark:text-rose-300">
          {{ otpError }}
        </div>
        <template v-else-if="otpData">
          <div
            v-if="otpData.latest_code"
            class="flex items-center justify-between gap-3 rounded-[8px] border border-amber-300/80 bg-amber-50/80 px-4 py-3 dark:border-amber-500/35 dark:bg-amber-500/10"
          >
            <div>
              <div class="text-[11px] font-medium text-amber-800 dark:text-amber-300">
                最新登录验证码 · <span class="tabular-nums">{{ otpData.latest_date }}</span>
              </div>
              <div class="mono mt-0.5 text-2xl font-bold tracking-[0.22em] text-[var(--ink)]">
                {{ otpData.latest_code }}
              </div>
            </div>
            <button
              type="button"
              class="btn btn-primary btn-sm shrink-0"
              @click="copyAccountValue(otpData.latest_code, '登录验证码')"
            >
              <Copy class="h-3.5 w-3.5" />
              复制验证码
            </button>
          </div>
          <div
            v-else
            class="rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-3 text-xs text-[var(--muted)]"
          >
            暂未在最近 777000 官方通知中检测到登录验证码。如需登录客户端，请先在目标设备输入手机号触发验证码后点击右上角「重新拉取」。
          </div>

          <div v-if="otpData.messages.length > 0" class="space-y-1.5">
            <div class="text-[11.5px] font-medium text-[var(--muted)]">
              最近 {{ otpData.messages.length }} 条 777000 官方通知
            </div>
            <div class="max-h-60 space-y-1.5 overflow-y-auto pr-0.5">
              <div
                v-for="m in otpData.messages"
                :key="m.id"
                class="rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-xs"
              >
                <div class="flex items-center justify-between gap-2">
                  <span class="mono text-[11px] text-[var(--muted)] tabular-nums">{{ m.date }}</span>
                  <button
                    v-if="m.code"
                    type="button"
                    class="badge badge-amber cursor-pointer font-mono font-semibold hover:opacity-80"
                    title="点击复制此条验证码"
                    @click="copyAccountValue(m.code, '登录验证码')"
                  >
                    {{ m.code }} · 复制
                  </button>
                </div>
                <p class="mt-1 whitespace-pre-wrap break-words text-[11.5px] leading-relaxed text-[var(--ink-secondary)]">
                  {{ m.text || '（无文本内容）' }}
                </p>
              </div>
            </div>
          </div>
        </template>
      </div>
    </div>

    <!-- Connection Modal -->
    <div v-if="connAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!savingConn && !connTesting && (connAccount = null)">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">单账号连接设置 · {{ accountLabel(connAccount) }}</h3>
        <div class="mt-4 space-y-3">
          <div class="segmented w-full">
            <button
              v-for="opt in [
                { k: 'global', l: '跟随全局' },
                { k: 'direct', l: '直连' },
                { k: 'proxy', l: '独立代理' },
              ]"
              :key="opt.k"
              type="button"
              :disabled="connTesting || savingConn"
              class="segmented-btn flex-1 disabled:opacity-50"
              :class="connDraft.mode === opt.k ? 'segmented-btn-active' : ''"
              @click="connDraft.mode = opt.k as any"
            >
              {{ opt.l }}
            </button>
          </div>
          <template v-if="connDraft.mode === 'proxy'">
            <div class="grid grid-cols-2 gap-2.5">
              <AppSelect
                v-model="connDraft.proxy_type"
                :disabled="connTesting || savingConn"
                :options="[
                  { value: 'socks5', label: 'SOCKS5' },
                  { value: 'http', label: 'HTTP CONNECT' },
                ]"
              />
              <input v-model.number="connDraft.port" type="number" min="1" max="65535" :disabled="connTesting || savingConn" class="input tabular-nums" placeholder="端口" />
            </div>
            <input v-model="connDraft.addr" maxlength="255" :disabled="connTesting || savingConn" class="input mono" placeholder="代理 IP 或域名，如 127.0.0.1" />
            <form class="grid grid-cols-2 gap-2.5" @submit.prevent>
              <input v-model="connDraft.username" autocomplete="off" :maxlength="connDraft.proxy_type === 'socks5' ? 255 : 512" :disabled="connTesting || savingConn" class="input" placeholder="用户名（可选）" />
              <input v-model="connDraft.password" type="password" autocomplete="new-password" :maxlength="connDraft.proxy_type === 'socks5' ? 255 : 512" :disabled="connTesting || savingConn" class="input" :placeholder="connDraft.password_required ? '已保存密码（留空保持不变）' : '密码（可选）'" />
            </form>
          </template>
          <div
            v-if="connTestResult"
            class="flex items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs"
            :class="
              connTestResult.ok
                ? 'border-emerald-200 bg-emerald-50 text-emerald-900 dark:border-emerald-500/30 dark:bg-emerald-500/10 dark:text-emerald-200'
                : 'border-rose-200 bg-rose-50 text-rose-900 dark:border-rose-500/30 dark:bg-rose-500/10 dark:text-rose-200'
            "
          >
            <span class="flex items-center gap-1.5">
              <CheckCircle2 v-if="connTestResult.ok" class="h-3.5 w-3.5 shrink-0 text-emerald-600 dark:text-emerald-400" />
              <ShieldAlert v-else class="h-3.5 w-3.5 shrink-0 text-rose-600 dark:text-rose-400" />
              {{ connTestResult.message }}
            </span>
            <span v-if="connTestResult.latency_ms > 0" class="mono shrink-0 font-semibold">
              {{ connTestResult.latency_ms }} ms
            </span>
          </div>
        </div>
        <div class="mt-6 flex items-center justify-between gap-2">
          <button class="btn btn-sm" :disabled="connTesting || savingConn" @click="testAccountConn">
            <Activity class="h-3.5 w-3.5" />
            {{ connTesting ? '测速中…' : '测试连通' }}
          </button>
          <div class="flex gap-2">
            <button class="btn" :disabled="savingConn || connTesting" @click="connAccount = null">取消</button>
            <button class="btn btn-primary" :disabled="savingConn || connTesting" @click="saveConnection">
              {{ savingConn ? '保存中…' : '保存配置' }}
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- SpamBot Reply Modal -->
    <div v-if="restrictionAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="restrictionAccountId = null">
      <div class="modal-panel w-full max-w-lg p-6">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">双向检测详情 · <span class="mono">{{ restrictionAccount.phone }}</span></h3>
          <span class="badge" :class="statusBadgeClass(restrictionAccount.restriction_status)">
            {{ restrictionAccount.restriction_status }}
          </span>
        </div>
        <p class="mt-1 text-xs text-[var(--muted)]">
          检测时间：{{ restrictionAccount.restriction_checked_at || '—' }} · {{ restrictionAccount.restriction_note }}
        </p>
        <div
          v-if="restrictionAccount.restriction_until"
          class="mt-2.5 rounded-[6px] bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:bg-amber-500/15 dark:text-amber-200"
        >
          预计自动解限时间：<span class="mono font-semibold">{{ restrictionAccount.restriction_until }}</span>（到期后系统将自动发起 @SpamBot 复检）
        </div>
        <div class="surface-muted mt-3.5 max-h-72 overflow-y-auto whitespace-pre-wrap p-3.5 text-xs leading-relaxed text-[var(--ink-secondary)]">
          {{ restrictionAccount.restriction_raw || '（无回复原文）' }}
        </div>
        <div class="mt-5 flex justify-end">
          <button class="btn" @click="restrictionAccountId = null">关闭</button>
        </div>
      </div>
    </div>

    <!-- Joined Groups & Mute/Archive Modal -->
    <JoinedGroupsModal :account="joinedAccount" @close="joinedAccount = null" />

    <!-- Batch Proxy Speed Test Modal -->
    <div v-if="showBatchTest" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!batchTesting && (showBatchTest = false)">
      <div class="modal-panel flex max-h-[85dvh] w-full max-w-3xl flex-col overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">批量代理连通性与延迟体检</h3>
            <p v-if="batchTestData" class="tabular-nums mt-0.5 text-xs text-[var(--muted)]">
              共测 {{ batchTestData.total }} 个账号：正常 {{ batchTestData.ok_count }} · 异常 {{ batchTestData.fail_count }}
            </p>
          </div>
          <div class="flex items-center gap-2">
            <button
              v-if="batchTestData && batchTestData.fail_count > 0"
              class="btn btn-danger btn-xs"
              @click="selectFailedProxyAccounts"
            >
              一键勾选异常账号 ({{ batchTestData.fail_count }})
            </button>
            <button class="btn btn-xs" :disabled="batchTesting" @click="showBatchTest = false">关闭</button>
          </div>
        </div>
        <div v-if="batchTesting" class="py-12 text-center text-xs text-[var(--muted)]">
          正在并发测试各账号至 Telegram DC2 的代理连通性，请稍候…
        </div>
        <div v-else-if="batchTestData" class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
          <table class="data-table">
            <thead>
              <tr>
                <th>账号</th>
                <th>连接方式</th>
                <th>结果</th>
                <th>延迟</th>
                <th>说明</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="r in batchTestData.results" :key="r.account_id">
                <td class="mono text-xs font-medium text-[var(--ink)]">{{ r.label }}</td>
                <td class="text-xs text-[var(--ink-secondary)]">{{ r.connection }}</td>
                <td>
                  <span class="badge" :class="r.ok ? 'badge-green' : 'badge-red'">
                    {{ r.ok ? '连通' : '失效' }}
                  </span>
                </td>
                <td class="mono tabular-nums text-xs">{{ r.ok ? `${r.latency_ms} ms` : '—' }}</td>
                <td class="text-xs text-[var(--muted)]">{{ r.message }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <!-- 分组标签单号 / 批量设置与全库治理弹窗 -->
    <AccountTagsModal
      :open="showTagModal"
      :target-account="tagTargetAccount"
      :selected-account-ids="Array.from(selectedIds)"
      :all-tags-with-counts="allTagsWithCounts"
      :initial-tab="tagModalInitialTab"
      @close="showTagModal = false"
      @tag-changed="handleTagManaged"
    />

    <!-- 账号安全管理弹窗（活跃设备与 2FA） -->
    <AccountSecurityModal :account="securityAccount" @close="securityAccount = null" />

    <!-- 批量账号安全加固弹窗 -->
    <BatchSecurityModal
      :open="showBatchSecurity"
      :account-ids="Array.from(selectedIds)"
      @close="showBatchSecurity = false"
    />

    <!-- @SpamBot 批量自动申诉弹窗 -->
    <div
      v-if="showSpamAppeal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!startingAppeal && (showSpamAppeal = false)"
    >
      <div class="modal-panel w-full max-w-lg space-y-3.5 p-6">
        <div class="flex items-center gap-2">
          <LifeBuoy class="h-4.5 w-4.5 text-amber-600 dark:text-amber-400" />
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            @SpamBot 批量自动申诉解封（已选 {{ selectedIds.size }} 个账号）
          </h3>
        </div>
        <p class="text-xs text-[var(--muted)]">
          自动依次向官方 <code>@SpamBot</code> 发送 <code>/start</code> → 点击申诉按钮（「This is a mistake / Yes / No! Never did that!」）→ 提交下方英文申诉理由并记录官方反馈，若账号实际无限制将自动跳过并刷新为无限制状态。
        </p>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">英文申诉理由正文</label>
          <textarea v-model="appealText" maxlength="600" :disabled="startingAppeal" rows="4" class="textarea text-xs"></textarea>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">账号间切换间隔（秒）</label>
          <input v-model.number="appealInterval" :disabled="startingAppeal" type="number" min="1" max="300" class="input !w-28 tabular-nums text-xs" />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="startingAppeal" @click="showSpamAppeal = false">取消</button>
          <button class="btn btn-primary" :disabled="startingAppeal || selectedIds.size === 0" @click="submitSpamAppeal">
            <LifeBuoy class="h-3.5 w-3.5" />
            {{ startingAppeal ? '启动中…' : '立即发起批量申诉' }}
          </button>
        </div>
      </div>
    </div>

    <!-- 批量清理历史私聊会话弹窗 -->
    <div
      v-if="showCleanDialogs"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="!startingClean && (showCleanDialogs = false)"
    >
      <div class="modal-panel w-full max-w-md space-y-3.5 p-6">
        <div class="flex items-center gap-2">
          <Eraser class="h-4.5 w-4.5 text-[var(--accent)]" />
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            批量清理历史会话（已选 {{ selectedIds.size }} 个账号）
          </h3>
        </div>
        <p class="text-xs text-[var(--muted)]">
          适用于老号换手整理、清除已注销死号或僵尸机器人对话；系统内置硬编码白名单，<strong>永久保护 777000 官方验证码、@SpamBot 及收藏夹（Saved Messages）</strong>，不触碰群组与频道。
        </p>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">清理范围</label>
          <AppSelect
            v-model="cleanScope"
            :disabled="startingClean"
            :options="[
              { value: 'deleted_users', label: '仅清理已注销账号（Deleted Account）' },
              { value: 'bots_only', label: '仅清理机器人会话（保留 @SpamBot）' },
              { value: 'private_all', label: '清理全部普通私聊（高危，保留 777000 / SpamBot）' },
            ]"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单账号最多清理会话数（1–500）</label>
          <input v-model.number="cleanMaxPerAccount" :disabled="startingClean" type="number" min="1" max="500" class="input !w-32 tabular-nums text-xs" />
        </div>
        <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink-secondary)]">
          <input v-model="cleanRevoke" :disabled="startingClean" type="checkbox" />
          <span>同时为对方删除聊天记录（Revoke，双边撤回）</span>
        </label>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="startingClean" @click="showCleanDialogs = false">取消</button>
          <button class="btn btn-primary" :disabled="startingClean || selectedIds.size === 0" @click="submitCleanDialogs">
            <Eraser class="h-3.5 w-3.5" />
            {{ startingClean ? '启动中…' : '开始清理会话' }}
          </button>
        </div>
      </div>
    </div>

    <!-- StringSession 导出结果弹窗 -->
    <div
      v-if="exportedStringData"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="exportedStringData = null"
    >
      <div class="modal-panel w-full max-w-2xl space-y-3 p-6">
        <div class="flex items-center justify-between gap-2">
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
              已导出 {{ exportedStringData.count }} 条 Telethon StringSession
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              每行一条标准 Telethon v1 字符串会话，请妥善保管切勿泄露给无关人员。
            </p>
          </div>
          <button class="btn btn-xs" @click="exportedStringData = null">关闭</button>
        </div>
        <textarea
          :value="exportedStringData.text"
          readonly
          rows="8"
          class="textarea mono text-[11px]"
        ></textarea>
        <div class="flex justify-end gap-2">
          <button class="btn btn-sm" @click="copyExportedStrings">复制全部</button>
          <button class="btn btn-primary btn-sm" @click="downloadExportedStrings">
            <Download class="h-3.5 w-3.5" />
            下载 .txt
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
