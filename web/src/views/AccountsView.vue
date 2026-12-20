<script setup lang="ts">
/**
 * Telegram 账号集中管理视图。
 *
 * 覆盖协议号/StringSession/tdata 批量导入、主号手机号登录、批量登录与双向检测、
 * 批量代理分配与测速、已加群查看与静音归档，以及活跃设备与两步验证安全管理。
 */
import { computed, ref, watch } from 'vue'
import {
  Activity,
  CheckCircle2,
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
  Tag,
  Trash2,
  Upload,
  Users,
} from 'lucide-vue-next'
import {
  accountLabel,
  api,
  computeAccountHealthScore,
  connectionLabel,
  statusBadgeClass,
  type AccountConnection,
  type AccountDailyQuotaSummary,
  type AccountRecord,
  type BatchProxyResultRow,
  type JoinedGroupInfo,
  type ProxyTestResult,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import AccountSecurityModal from '../components/accounts/AccountSecurityModal.vue'
import BatchProxyModal from '../components/accounts/BatchProxyModal.vue'
import BatchSecurityModal from '../components/accounts/BatchSecurityModal.vue'
import PhoneLoginModal from '../components/accounts/PhoneLoginModal.vue'
import ProxyPoolModal from '../components/accounts/ProxyPoolModal.vue'
import { askConfirm, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'open-history', accountId: string): void }>()

const search = ref('')
const statusFilter = ref<'all' | 'valid' | 'restricted' | 'invalid' | 'unchecked' | 'low_health'>('all')
const tagFilter = ref('')
const proxyHostFilter = ref('')
const checkConcurrency = ref<number>(3)
const page = ref(1)
const pageSize = ref(10)
const selectedIds = ref<Set<string>>(new Set())
const exporting = ref(false)
const batchRefreshingGroups = ref(false)

/** 统计各独立代理 IP:Port 被多少账号共享（防多号共 IP 连坐风控）。 */
function proxyEndpointKey(a: AccountRecord): string {
  if (a.connection.mode === 'proxy' && a.connection.addr) {
    return `${a.connection.proxy_type}://${a.connection.addr.toLowerCase()}:${a.connection.port}`
  }
  return ''
}

const proxyDensityMap = computed(() => {
  const counts = new Map<string, number>()
  for (const a of store.accounts) {
    const k = proxyEndpointKey(a)
    if (k) counts.set(k, (counts.get(k) || 0) + 1)
  }
  return counts
})

const crowdedProxies = computed(() =>
  Array.from(proxyDensityMap.value.entries())
    .filter(([, count]) => count >= 5)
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
  const shareCnt = ep ? proxyDensityMap.value.get(ep) || 0 : 0
  return computeAccountHealthScore(a, shareCnt, todayQuotaMap.value.get(a.id))
}

function exportFilteredCsv() {
  if (filtered.value.length === 0) return toast('当前筛选结果为空', 'info')
  const esc = (v: string) => {
    const raw = String(v ?? '')
    const safe = /^[=+\-@\t\r]/.test(raw) ? `'${raw}` : raw
    return `"${safe.replace(/"/g, '""')}"`
  }
  const rows = [
    ['phone', 'name', 'username', 'status', 'restriction_status', 'restriction_until', 'tags', 'proxy', 'remark'].join(','),
    ...filtered.value.map((a) =>
      [
        esc(a.phone),
        esc(a.name),
        esc(a.username ? `@${a.username}` : ''),
        esc(a.status),
        esc(a.restriction_status || ''),
        esc(a.restriction_until || ''),
        esc((a.tags || []).join(' ')),
        esc(connectionLabel(a.connection)),
        esc(a.remark || ''),
      ].join(','),
    ),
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
const importTab = ref<'files' | 'string'>('files')
const importFiles = ref<File[]>([])
const importDragging = ref(false)
const importRemark = ref('')
const importTagsText = ref('')
const importPasscode = ref('')
const importStringText = ref('')
const importErrors = ref<string[]>([])
const importConn = ref<AccountConnection>({
  mode: 'global',
  proxy_type: 'socks5',
  addr: '',
  port: 1080,
  username: '',
  password: '',
  password_required: false,
})
const importAutoAssignProxy = ref(false)
const importing = ref(false)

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
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选需要申诉的账号', 'error')
  startingAppeal.value = true
  try {
    const task = await api.startSpamAppealTask({
      account_ids: ids,
      appeal_text: appealText.value.trim() || undefined,
      interval: Math.max(1, Number(appealInterval.value) || 5),
    })
    showSpamAppeal.value = false
    toast(`已启动 @SpamBot 批量自动申诉任务（${ids.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message || '启动申诉任务失败', 'error')
  } finally {
    startingAppeal.value = false
  }
}

async function submitCleanDialogs() {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选需要清理会话的账号', 'error')
  const scopeLabel =
    cleanScope.value === 'deleted_users'
      ? '已注销账号 (Deleted Account)'
      : cleanScope.value === 'bots_only'
        ? '机器人会话 (排除 @SpamBot)'
        : '全部普通私聊会话'
  const ok = await askConfirm({
    title: '确认启动批量清理历史会话',
    message: `将对 ${ids.length} 个账号清理「${scopeLabel}」（单号上限 ${cleanMaxPerAccount.value} 个，${cleanRevoke.value ? '双向删除对方记录' : '仅删除本号侧会话'}）。\n系统内置白名单将永久保护 Telegram 777000 官方通知、@SpamBot 及 Saved Messages。`,
    confirmText: '开始清理',
    danger: cleanScope.value === 'private_all',
  })
  if (!ok) return
  startingClean.value = true
  try {
    const task = await api.startCleanDialogsTask({
      account_ids: ids,
      scope: cleanScope.value,
      revoke: cleanRevoke.value,
      max_per_account: Math.max(1, Math.min(500, Number(cleanMaxPerAccount.value) || 100)),
    })
    showCleanDialogs.value = false
    toast(`已启动批量清理历史会话任务（${ids.length} 个账号）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message || '启动清理任务失败', 'error')
  } finally {
    startingClean.value = false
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

// 分组标签编辑弹窗（支持单号编辑与批量追加/覆盖/移除/流转）
const showTagModal = ref(false)
const tagTargetAccount = ref<AccountRecord | null>(null)
const tagBatchMode = ref<'add' | 'set' | 'remove' | 'replace'>('add')
const tagDraftText = ref('')
const tagRemoveDraftText = ref('')
const tagBusy = ref(false)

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

function parseTagInput(raw: string): string[] {
  return raw
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function appendTagChipToDraft(tag: string, target: 'main' | 'remove' = 'main') {
  const refTarget = target === 'remove' ? tagRemoveDraftText : tagDraftText
  const cur = parseTagInput(refTarget.value)
  if (!cur.some((t) => t.toLowerCase() === tag.toLowerCase())) {
    cur.push(tag)
  }
  refTarget.value = cur.join(', ')
}

function openSingleTags(a: AccountRecord) {
  tagTargetAccount.value = a
  tagBatchMode.value = 'set'
  tagDraftText.value = (a.tags || []).join(', ')
  tagRemoveDraftText.value = ''
  showTagModal.value = true
}

function openBatchTags() {
  if (selectedIds.value.size === 0) return toast('请先勾选需要设置标签的账号', 'error')
  tagTargetAccount.value = null
  tagBatchMode.value = 'add'
  tagDraftText.value = ''
  tagRemoveDraftText.value = ''
  showTagModal.value = true
}

async function submitTagsModal() {
  const tags = parseTagInput(tagDraftText.value)
  const removeTags = parseTagInput(tagRemoveDraftText.value)
  if (!tagTargetAccount.value && tagBatchMode.value === 'replace') {
    if (tags.length === 0 && removeTags.length === 0) {
      return toast('标签流转请至少填写要移除的旧标签或要追加的新标签', 'error')
    }
  } else if (!tagTargetAccount.value && tagBatchMode.value !== 'set' && tags.length === 0) {
    return toast('请输入至少一个标签名称', 'error')
  }
  tagBusy.value = true
  try {
    if (tagTargetAccount.value) {
      await api.updateAccountTags(tagTargetAccount.value.id, tags)
      toast(`已更新 ${tagTargetAccount.value.phone} 的分组标签`, 'success')
    } else {
      const ids = Array.from(selectedIds.value)
      const res = await api.batchUpdateTags(
        ids,
        tagBatchMode.value,
        tags,
        tagBatchMode.value === 'replace' ? removeTags : [],
      )
      toast(
        tagBatchMode.value === 'replace'
          ? `已完成 ${res.updated} 个账号的标签流转`
          : `已批量更新 ${res.updated} 个账号的分组标签`,
        'success',
      )
    }
    showTagModal.value = false
  } catch (e: any) {
    toast(e.message || '保存标签失败', 'error')
  } finally {
    tagBusy.value = false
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

// Restriction raw modal
const restrictionAccount = ref<AccountRecord | null>(null)

// Joined groups & Mute/Archive modal
const joinedAccount = ref<AccountRecord | null>(null)
const joinedMeta = ref<{ fetched_at: string; complete: boolean; note: string; groups: JoinedGroupInfo[] } | null>(null)
const joinedLoading = ref(false)
const joinedSearch = ref('')
const showExclEditor = ref(false)
const exclText = ref('')

const filtered = computed(() => {
  const q = search.value.trim().toLowerCase()
  return store.accounts.filter((a) => {
    if (statusFilter.value === 'valid' && a.status !== '可用') return false
    if (
      statusFilter.value === 'restricted' &&
      !['双向受限', '永久受限'].includes(a.restriction_status)
    )
      return false
    if (
      statusFilter.value === 'invalid' &&
      !['登录失效', '连接失败', '检测失败', '连接超时'].includes(a.status)
    )
      return false
    if (statusFilter.value === 'unchecked' && a.status !== '未检测') return false
    if (statusFilter.value === 'low_health' && accountHealth(a).score >= 65) return false
    if (tagFilter.value === '__untagged__') {
      if ((a.tags || []).length > 0) return false
    } else if (tagFilter.value) {
      if (!(a.tags || []).includes(tagFilter.value)) return false
    }
    if (proxyHostFilter.value) {
      if (proxyEndpointKey(a) !== proxyHostFilter.value) return false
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
})

const totalPages = computed(() => Math.max(1, Math.ceil(filtered.value.length / pageSize.value)))
// 删除末页账号或条件收敛时自动夹紧页码，并剔除勾选集合中已不存在的陈旧账号 ID
watch(totalPages, (tp) => {
  if (page.value > tp) page.value = tp
})
watch(
  () => store.accounts,
  (list) => {
    if (selectedIds.value.size === 0) return
    const valid = new Set(list.map((a) => a.id))
    let changed = false
    const next = new Set<string>()
    for (const id of selectedIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedIds.value = next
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
    .filter((a) => a.status === '可用' && !['双向受限', '永久受限'].includes(a.restriction_status))
    .map((a) => a.id)
  if (ids.length === 0) return toast('当前没有状态为「可用」且未受限的账号', 'info')
  selectedIds.value = new Set(ids)
  toast(`已勾选 ${ids.length} 个可用账号`, 'info')
}

function clearSelection() {
  selectedIds.value = new Set()
}

async function exportZip() {
  exporting.value = true
  try {
    const ids = Array.from(selectedIds.value)
    await api.exportAccounts(ids)
    toast(ids.length > 0 ? `已导出 ${ids.length} 个账号备份` : '已导出全部账号备份', 'success')
  } catch (e: any) {
    toast(e.message || '导出失败', 'error')
  } finally {
    exporting.value = false
  }
}

function openBatchProxy() {
  if (selectedIds.value.size === 0) return toast('请先勾选需要配置代理的账号', 'error')
  showBatchProxy.value = true
}

function openBatchRemark() {
  if (selectedIds.value.size === 0) return toast('请先勾选需要修改备注的账号', 'error')
  batchRemarkDraft.value = ''
  showBatchRemark.value = true
}

async function submitBatchRemark() {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return
  batchRemarkBusy.value = true
  try {
    const res = await api.batchUpdateRemark(ids, batchRemarkDraft.value)
    toast(`已批量更新 ${res.updated} 个账号备注`, 'success')
    showBatchRemark.value = false
  } catch (e: any) {
    toast(e.message || '批量修改备注失败', 'error')
  } finally {
    batchRemarkBusy.value = false
  }
}

async function exportStringSessions() {
  if (exportingString.value) return
  exportingString.value = true
  try {
    const ids = Array.from(selectedIds.value)
    exportedStringData.value = await api.exportStringSessions(ids)
    toast(`已生成 ${exportedStringData.value.count} 条 Telethon StringSession`, 'success')
  } catch (e: any) {
    toast(e.message || '导出 StringSession 失败', 'error')
  } finally {
    exportingString.value = false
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
  importErrors.value = []
  importFiles.value = []
  importStringText.value = ''
  importTagsText.value = ''
  importPasscode.value = ''
  importTab.value = 'files'
  showImport.value = true
}

function onPickFiles(e: Event) {
  const input = e.target as HTMLInputElement
  if (input.files) {
    importFiles.value = Array.from(input.files)
    importErrors.value = []
  }
}

function onDropFiles(e: DragEvent) {
  importDragging.value = false
  if (e.dataTransfer?.files?.length) {
    importFiles.value = Array.from(e.dataTransfer.files)
    importErrors.value = []
  }
}

async function doImport() {
  importing.value = true
  importErrors.value = []
  try {
    let res: {
      added: number
      skipped: number
      errors: string[]
      accounts: AccountRecord[]
      auto_assigned_proxies?: number
    }
    if (importTab.value === 'string') {
      if (!importStringText.value.trim()) {
        toast('请粘贴至少一条 Telethon StringSession', 'error')
        return
      }
      const parsedTags = importTagsText.value
        .split(/[,，\n;]+/)
        .map((s) => s.trim().replace(/^#/, ''))
        .filter(Boolean)
      res = await api.importStringSessions({
        sessions_text: importStringText.value,
        remark: importRemark.value.trim(),
        tags: parsedTags,
        connection: importConn.value,
        auto_assign_proxy: importAutoAssignProxy.value,
      })
    } else {
      if (importFiles.value.length === 0) {
        toast('请先选择或拖入 .session / .json / .zip / tdata 文件', 'error')
        return
      }
      const fd = new FormData()
      fd.append('remark', importRemark.value.trim())
      if (importTagsText.value.trim()) fd.append('tags', importTagsText.value.trim())
      if (importPasscode.value) fd.append('passcode', importPasscode.value)
      fd.append('connection', JSON.stringify(importConn.value))
      if (importAutoAssignProxy.value) fd.append('auto_assign_proxy', '1')
      for (const f of importFiles.value) {
        fd.append('files', f, f.name)
      }
      res = await api.importAccounts(fd)
    }
    const proxyHint =
      res.auto_assigned_proxies && res.auto_assigned_proxies > 0
        ? `，已从代理池自动绑定 ${res.auto_assigned_proxies} 个节点`
        : ''
    const msg = `新增 ${res.added} 个账号，跳过重复 ${res.skipped} 个${proxyHint}${res.errors.length ? `，异常 ${res.errors.length} 个` : ''}`
    toast(msg, res.errors.length > 0 ? 'info' : 'success')
    if (res.errors.length > 0) {
      importErrors.value = res.errors
    } else {
      showImport.value = false
      importFiles.value = []
      importStringText.value = ''
      importRemark.value = ''
      importTagsText.value = ''
    }
  } catch (e: any) {
    toast(e.message || '导入失败', 'error')
  } finally {
    importing.value = false
  }
}

async function runBatchProxyTest() {
  const ids = Array.from(selectedIds.value)
  showBatchTest.value = true
  batchTesting.value = true
  batchTestData.value = null
  try {
    batchTestData.value = await api.batchTestProxy(ids)
  } catch (e: any) {
    toast(e.message || '批量代理测速失败', 'error')
  } finally {
    batchTesting.value = false
  }
}

async function runBatchRefreshGroups() {
  if (batchRefreshingGroups.value) return
  const ids = Array.from(selectedIds.value)
  const targetCount = ids.length > 0 ? ids.length : store.accounts.length
  if (targetCount === 0) return toast('当前没有可刷新群组的账号', 'info')
  batchRefreshingGroups.value = true
  try {
    const res = await api.batchRefreshGroups(ids)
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
    toast(e.message || '批量刷新群组缓存失败', 'error')
  } finally {
    batchRefreshingGroups.value = false
  }
}

function selectFailedProxyAccounts() {
  if (!batchTestData.value) return
  const failed = batchTestData.value.results.filter((r) => !r.ok).map((r) => r.account_id)
  if (failed.length === 0) return toast('没有测速失败的账号', 'info')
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

async function startLoginCheck() {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  try {
    const task = await api.checkLogin(ids, undefined, checkConcurrency.value)
    toast(`已启动登录检测（${ids.length} 个账号 · 并发 ${checkConcurrency.value}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function startRestrictionCheck() {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  const ok = await askConfirm({
    title: '批量检测双向状态',
    message: `将使用已选的 ${ids.length} 个账号（并发 ${checkConcurrency.value} 号），分别向官方 @SpamBot 发送 /start 并解析回复原文。\n\n不会联系任何陌生人，也不会自动提交申诉。`,
    confirmText: '开始检测',
  })
  if (!ok) return
  try {
    const task = await api.checkRestrictions(ids, undefined, checkConcurrency.value)
    toast(`已启动双向检测（${ids.length} 个账号 · 并发 ${checkConcurrency.value}）`, 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

const invalidZombieAccounts = computed(() =>
  store.accounts.filter((a) => a.status === '登录失效'),
)

async function cleanupInvalidZombies() {
  const zombies = invalidZombieAccounts.value
  if (zombies.length === 0) return toast('当前没有登录失效的僵尸号', 'info')
  const ok = await askConfirm({
    title: `一键清理登录失效账号 (${zombies.length} 个)`,
    message: `将永久移除全部 ${zombies.length} 个状态为「登录失效」的僵尸号，并清理对应的 .session / .json 文件。此操作无法撤销，确认继续？`,
    confirmText: '确认清理失效号',
    danger: true,
  })
  if (!ok) return
  try {
    const ids = zombies.map((a) => a.id)
    await api.deleteAccounts(ids, true)
    const next = new Set(selectedIds.value)
    for (const id of ids) next.delete(id)
    selectedIds.value = next
    toast(`已清理 ${ids.length} 个登录失效僵尸号`, 'success')
  } catch (e: any) {
    toast(e.message || '清理失效号失败', 'error')
  }
}

async function removeSelected() {
  const ids = Array.from(selectedIds.value)
  if (ids.length === 0) return toast('请先勾选账号', 'error')
  const ok = await askConfirm({
    title: '移除已选账号',
    message: `确定从系统移除勾选的 ${ids.length} 个账号，并清理服务端存储的对应 .session / .json 文件？此操作无法撤销。`,
    confirmText: '确认移除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteAccounts(ids, true)
    selectedIds.value = new Set()
    toast(`已移除 ${ids.length} 个账号`, 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

function openRemark(a: AccountRecord) {
  remarkAccount.value = a
  remarkDraft.value = a.remark || ''
}

async function saveRemark() {
  if (!remarkAccount.value) return
  try {
    await api.updateRemark(remarkAccount.value.id, remarkDraft.value)
    toast('备注已更新', 'success')
    remarkAccount.value = null
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

function openConnection(a: AccountRecord) {
  connAccount.value = a
  connDraft.value = { ...a.connection }
  connTestResult.value = null
}

async function testAccountConn() {
  connTesting.value = true
  connTestResult.value = null
  try {
    connTestResult.value = await api.testProxy({
      mode: connDraft.value.mode,
      proxy_type: connDraft.value.proxy_type,
      addr: connDraft.value.addr,
      port: Number(connDraft.value.port),
      username: connDraft.value.username,
      password: connDraft.value.password,
    })
  } catch (e: any) {
    connTestResult.value = {
      ok: false,
      latency_ms: 0,
      target: 'Telegram DC2',
      message: e.message || '测速失败',
    }
  } finally {
    connTesting.value = false
  }
}

async function saveConnection() {
  if (!connAccount.value) return
  try {
    await api.updateConnection(connAccount.value.id, connDraft.value)
    toast('账号连接方式已保存', 'success')
    connAccount.value = null
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function openJoinedGroups(a: AccountRecord) {
  joinedAccount.value = a
  joinedMeta.value = null
  joinedSearch.value = ''
  showExclEditor.value = false
  exclText.value = (store.settings?.archive_exclusions || []).join('\n')
  const targetId = a.id
  try {
    const res = await api.getJoinedGroups(targetId)
    // 竞态保护：若加载期间用户已切换或关闭弹窗，丢弃过时响应
    if (joinedAccount.value?.id !== targetId) return
    joinedMeta.value = res
  } catch (e: any) {
    if (joinedAccount.value?.id === targetId) toast(e.message, 'error')
  }
}

async function refreshJoined() {
  const targetId = joinedAccount.value?.id
  if (!targetId) return
  joinedLoading.value = true
  try {
    const res = await api.refreshJoinedGroups(targetId)
    if (joinedAccount.value?.id !== targetId) return
    joinedMeta.value = res
    toast(`已刷新，共 ${res.groups.length} 个群组/频道`, 'success')
  } catch (e: any) {
    if (joinedAccount.value?.id === targetId) toast(e.message, 'error')
  } finally {
    if (joinedAccount.value?.id === targetId || !joinedAccount.value) {
      joinedLoading.value = false
    }
  }
}

const filteredJoined = computed(() => {
  const list = joinedMeta.value?.groups || []
  const q = joinedSearch.value.trim().toLowerCase()
  if (!q) return list
  return list.filter(
    (g) =>
      g.title.toLowerCase().includes(q) ||
      String(g.id).includes(q) ||
      g.link.toLowerCase().includes(q),
  )
})

async function runMuteArchive(saveExcl: boolean) {
  if (!joinedAccount.value) return
  const exclusions = exclText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  try {
    const task = await api.startMuteArchive(joinedAccount.value.id, exclusions, saveExcl)
    if (saveExcl && store.settings) {
      store.settings.archive_exclusions = exclusions
    }
    toast('已创建静音并归档任务', 'success')
    showExclEditor.value = false
    joinedAccount.value = null
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message, 'error')
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- Action Toolbar -->
    <div class="card space-y-3 p-4">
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
          <button
            v-if="store.accounts.length > 0 && store.role === 'admin'"
            class="btn"
            :disabled="exporting"
            @click="exportZip"
          >
            <Download class="h-3.5 w-3.5" />
            {{ exporting ? '打包中…' : selectedIds.size > 0 ? `导出已选 (${selectedIds.size})` : '导出全部备份' }}
          </button>
          <button
            v-if="store.accounts.length > 0 && store.role === 'admin'"
            class="btn"
            :disabled="exportingString"
            title="导出标准 Telethon v1 StringSession 文本（便于跨工具/脚本复用）"
            @click="exportStringSessions"
          >
            <KeyRound class="h-3.5 w-3.5" />
            {{ exportingString ? '导出中…' : '导出 StringSession' }}
          </button>
          <div class="mx-0.5 hidden h-5 w-px bg-slate-200 sm:block"></div>
          <AppSelect
            v-model="checkConcurrency"
            :options="[
              { value: 1, label: '体检 1并发' },
              { value: 2, label: '体检 2并发' },
              { value: 3, label: '体检 3并发' },
              { value: 5, label: '体检 5并发' },
            ]"
            size="sm"
            fit
            tabular
            title="登录检测与双向检测并发账号数（独立代理建议 3–5 并发，可提速 3–5 倍）"
          />
          <button class="btn" :disabled="selectedIds.size === 0" @click="startLoginCheck">
            <RefreshCw class="h-3.5 w-3.5" />
            检测登录 <span v-if="selectedIds.size" class="tabular-nums">({{ selectedIds.size }})</span>
          </button>
          <button class="btn" :disabled="selectedIds.size === 0" @click="startRestrictionCheck">
            <ShieldCheck class="h-3.5 w-3.5" />
            批量检测双向
          </button>
          <button
            class="btn"
            :disabled="selectedIds.size === 0"
            title="针对双向受限账号批量向 @SpamBot 提交多步自动申诉解封"
            @click="showSpamAppeal = true"
          >
            <LifeBuoy class="h-3.5 w-3.5 text-amber-600" />
            @SpamBot 申诉
          </button>
          <button
            class="btn"
            :disabled="selectedIds.size === 0"
            title="批量清理已注销死号、旧机器人或历史私聊会话（永久保护 777000 与 @SpamBot）"
            @click="showCleanDialogs = true"
          >
            <Eraser class="h-3.5 w-3.5" />
            清理会话
          </button>
          <button class="btn" :disabled="selectedIds.size === 0" @click="openBatchProxy">
            <Globe class="h-3.5 w-3.5" />
            批量代理
          </button>
          <button
            class="btn"
            title="管理可复用代理资产池、并发测速与坏代理一键故障迁移"
            @click="showProxyPool = true"
          >
            <Globe class="h-3.5 w-3.5 text-[var(--accent)]" />
            代理资产池
          </button>
          <button
            class="btn"
            :disabled="store.accounts.length === 0 || batchTesting"
            title="一键并发测试已选（或全部）账号的代理延迟与连通性"
            @click="runBatchProxyTest"
          >
            <Activity class="h-3.5 w-3.5" />
            {{ selectedIds.size > 0 ? `代理测速 (${selectedIds.size})` : '全部代理测速' }}
          </button>
          <button
            class="btn"
            :disabled="store.accounts.length === 0 || batchRefreshingGroups"
            title="并发拉取已选（或全部）账号已加入群组列表并写入本地缓存，便于群发选群与死群治理"
            @click="runBatchRefreshGroups"
          >
            <FolderOpen class="h-3.5 w-3.5" :class="{ 'animate-pulse': batchRefreshingGroups }" />
            {{
              batchRefreshingGroups
                ? '同步群组中…'
                : selectedIds.size > 0
                  ? `刷新群组 (${selectedIds.size})`
                  : '批量刷新群组'
            }}
          </button>
          <button class="btn" :disabled="selectedIds.size === 0" @click="openBatchRemark">
            <Pencil class="h-3.5 w-3.5" />
            批量备注
          </button>
          <button class="btn" :disabled="selectedIds.size === 0" @click="openBatchTags">
            <Tag class="h-3.5 w-3.5" />
            批量标签
          </button>
          <button
            v-if="store.role === 'admin'"
            class="btn"
            :disabled="selectedIds.size === 0"
            title="批量应用隐私保护（隐藏手机号/禁拉群/隐上线）、踢出其他设备或统一设 2FA"
            @click="showBatchSecurity = true"
          >
            <ShieldCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
            批量安全加固
          </button>
          <button class="btn btn-danger" :disabled="selectedIds.size === 0" @click="removeSelected">
            <Trash2 class="h-3.5 w-3.5" />
            移除勾选
          </button>
        </div>
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2.5 border-t border-[var(--line-subtle)] pt-3">
        <div class="flex flex-wrap items-center gap-2">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-slate-400" />
            <input
              v-model="search"
              class="input !w-60 !pl-8"
              placeholder="搜索手机号 / 姓名 / 备注…"
              @input="page = 1"
            />
          </div>
          <AppSelect
            v-model="statusFilter"
            :options="[
              { value: 'all', label: `全部状态 (${store.accounts.length})` },
              { value: 'valid', label: '仅看可用' },
              { value: 'low_health', label: '健康分预警 (<65)' },
              { value: 'restricted', label: '双向 / 永久受限' },
              { value: 'invalid', label: '登录失效 / 连接失败' },
              { value: 'unchecked', label: '尚未检测' },
            ]"
            fit
            :menu-min-width="180"
            @change="page = 1"
          />
        </div>

        <div class="flex flex-wrap items-center gap-1.5">
          <button
            v-if="invalidZombieAccounts.length > 0"
            class="btn btn-danger btn-xs"
            title="一键移除全部状态为「登录失效」的僵尸账号及 session 文件"
            @click="cleanupInvalidZombies"
          >
            <Trash2 class="h-3 w-3" />
            清理失效号 ({{ invalidZombieAccounts.length }})
          </button>
          <button v-if="filtered.length > 0" class="btn btn-xs" @click="exportFilteredCsv">
            <Download class="h-3 w-3" />
            导出清单 CSV
          </button>
          <button v-if="store.accounts.length > 0" class="btn btn-xs" @click="selectValidAccounts">
            全选可用
          </button>
          <button v-if="filtered.length > 0" class="btn btn-xs" @click="selectAllAccounts">
            全选当前筛选 ({{ filtered.length }})
          </button>
          <button v-if="selectedIds.size > 0" class="btn btn-ghost btn-xs" @click="clearSelection">
            取消勾选 ({{ selectedIds.size }})
          </button>
        </div>
      </div>

      <!-- 同代理 IP 绑号过密风控提示条 -->
      <div
        v-if="crowdedProxies.length > 0 || proxyHostFilter"
        class="flex flex-wrap items-center gap-2 rounded-[6px] border border-amber-300/70 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200"
      >
        <ShieldAlert class="h-3.5 w-3.5 shrink-0 text-amber-600 dark:text-amber-400" />
        <span class="font-medium">同代理 IP 过密告警（≥5 号共用易连坐）：</span>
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
              ? 'bg-[var(--accent)] text-white'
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
      </div>
    </div>

    <!-- Accounts Table Card -->
    <div class="card overflow-hidden">
      <!-- Composed Empty State when zero accounts -->
      <div
        v-if="store.accounts.length === 0"
        class="flex flex-col items-center justify-center px-6 py-16 text-center"
      >
        <div class="flex h-11 w-11 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
          <Users class="h-5 w-5" />
        </div>
        <h3 class="mt-4 text-[15px] font-semibold text-slate-900">还没有接入 Telegram 账号</h3>
        <p class="mt-1.5 max-w-md text-[13px] leading-relaxed text-slate-500">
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
                  <input type="checkbox" :checked="allPageChecked" @change="togglePageAll" />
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
                <td colspan="7" class="py-12 text-center text-xs text-slate-400">
                  没有匹配「{{ search }}」的账号
                </td>
              </tr>
              <tr v-for="a in pageAccounts" :key="a.id">
                <td>
                  <input type="checkbox" :checked="selectedIds.has(a.id)" @change="toggleSelect(a.id)" />
                </td>
                <td>
                  <div class="flex items-center gap-1.5">
                    <span class="mono text-[13px] font-semibold text-slate-900">{{ a.phone }}</span>
                    <span v-if="a.is_master" class="badge badge-blue">主号</span>
                  </div>
                  <button
                    class="mt-0.5 inline-flex items-center gap-1 text-[11.5px] text-slate-500 hover:text-[#1e56d9]"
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
                  </div>
                </td>
                <td>
                  <div class="font-medium text-slate-800">{{ a.name || '—' }}</div>
                  <div class="mono text-[11.5px] text-slate-500">
                    {{ a.username ? '@' + a.username : '未设置用户名' }}
                  </div>
                  <div v-if="a.about" class="mt-0.5 max-w-xs truncate text-[11.5px] text-slate-400" :title="a.about">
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
                  </div>
                </td>
                <td>
                  <template v-if="a.restriction_status">
                    <button
                      class="badge cursor-pointer transition hover:opacity-80"
                      :class="statusBadgeClass(a.restriction_status)"
                      title="点击查看 @SpamBot 回复原文"
                      @click="restrictionAccount = a"
                    >
                      {{ a.restriction_status }}
                    </button>
                    <div
                      v-if="a.restriction_status === '双向受限' && a.restriction_until"
                      class="mt-1 tabular-nums text-[11px] text-amber-700 dark:text-amber-300"
                      title="预计自动解除时间（到期后后台将自动复检）"
                    >
                      解限 {{ a.restriction_until }}
                    </div>
                  </template>
                  <span v-else class="text-xs text-slate-400">尚未检测</span>
                </td>
                <td class="whitespace-nowrap">
                  <div class="inline-flex items-center gap-1">
                    <button
                      class="inline-flex items-center gap-1.5 whitespace-nowrap rounded-md px-2 py-1 text-xs font-medium text-slate-600 transition hover:bg-slate-100 hover:text-[#1e56d9]"
                      @click="openConnection(a)"
                    >
                      <Globe class="h-3.5 w-3.5 shrink-0 text-slate-400" />
                      {{ connectionLabel(a.connection) }}
                    </button>
                    <span
                      v-if="proxyEndpointKey(a) && (proxyDensityMap.get(proxyEndpointKey(a)) || 0) >= 4"
                      class="badge badge-amber tabular-nums"
                      :title="`共有 ${proxyDensityMap.get(proxyEndpointKey(a))} 个账号绑定此代理节点`"
                    >
                      ×{{ proxyDensityMap.get(proxyEndpointKey(a)) }}
                    </span>
                  </div>
                </td>
                <td class="whitespace-nowrap text-right">
                  <div class="inline-flex items-center gap-1">
                    <button class="btn btn-xs" title="查看此账号的历史消息与回复" @click="emit('open-history', a.id)">
                      <MessageSquare class="h-3 w-3" />
                      消息
                    </button>
                    <button class="btn btn-xs" @click="openJoinedGroups(a)">
                      <FolderOpen class="h-3 w-3" />
                      群组
                    </button>
                    <button
                      v-if="store.role === 'admin'"
                      class="btn btn-xs"
                      title="查看活跃登录设备与 2FA 两步验证（仅超级管理员）"
                      @click="openSecurityModal(a)"
                    >
                      <KeyRound class="h-3 w-3" />
                      安全
                    </button>
                    <button class="btn btn-xs" @click="openConnection(a)">代理</button>
                    <button class="btn btn-xs" @click="openRemark(a)">备注</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-3 text-xs text-slate-500">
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

    <!-- Import Modal with File/ZIP/tdata & StringSession Tabs -->
    <div v-if="showImport" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="showImport = false">
      <div class="modal-panel w-full max-w-lg p-6">
        <h3 class="text-[16px] font-semibold text-slate-900">导入账号（协议号 / tdata / StringSession）</h3>
        <div class="segmented mt-3 w-full">
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="importTab === 'files' ? 'segmented-btn-active' : ''"
            @click="importTab = 'files'"
          >
            .session + .json / ZIP / tdata
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="importTab === 'string' ? 'segmented-btn-active' : ''"
            @click="importTab = 'string'"
          >
            StringSession 批量粘贴
          </button>
        </div>

        <div class="mt-4 space-y-3.5">
          <template v-if="importTab === 'files'">
            <label
              class="dropzone flex cursor-pointer flex-col items-center justify-center px-4 py-6 text-center"
              :class="importDragging ? 'dropzone-active' : ''"
              @dragover.prevent="importDragging = true"
              @dragleave.prevent="importDragging = false"
              @drop.prevent="onDropFiles"
            >
              <Upload class="h-6 w-6 text-[#1e56d9]" />
              <span class="mt-2 text-[13px] font-medium text-slate-700">
                点击选择或拖入协议号 / Pyrogram session / tdata ZIP 压缩包
              </span>
              <span class="mt-1 text-xs text-slate-400">
                自动配对 Telethon/Pyrogram .session + .json，或自动识别 Telegram Desktop tdata ZIP
              </span>
              <span v-if="importFiles.length > 0" class="badge badge-blue mt-3 tabular-nums">
                已选择 {{ importFiles.length }} 个文件
              </span>
              <input type="file" multiple accept=".session,.json,.zip" class="hidden" @change="onPickFiles" />
            </label>
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">tdata 本地密码（仅加密 tdata 需填，通常留空）</label>
              <input v-model="importPasscode" type="password" class="input" placeholder="无本地密码留空" />
            </div>
          </template>
          <template v-else>
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">
                Telethon v1 StringSession（每行一条，以字符 1 开头）
              </label>
              <textarea
                v-model="importStringText"
                rows="5"
                class="textarea mono text-xs"
                placeholder="1BVtsOHoBu...&#10;1AgAOMTQ5..."
              ></textarea>
              <p class="mt-1 text-[11px] text-slate-400">
                自动沿用已有账号 API 配置（或桌面端默认 API），导入后可直接一键检测登录读取真实手机号。
              </p>
            </div>
          </template>

          <div
            v-if="importErrors.length > 0"
            class="max-h-28 overflow-y-auto rounded-lg border border-rose-200 bg-rose-50 p-3 text-xs text-rose-700"
          >
            <div class="font-semibold">以下条目校验未通过：</div>
            <ul class="mt-1 list-disc pl-4">
              <li v-for="(err, idx) in importErrors" :key="idx">{{ err }}</li>
            </ul>
          </div>

          <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">批量备注（可选）</label>
              <input v-model="importRemark" class="input" placeholder="如：美区号-批次A" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-slate-600">初始分组标签（可选，逗号分隔）</label>
              <input v-model="importTagsText" class="input" placeholder="如：新号池, 欧美, 客服号" />
            </div>
            <div class="sm:col-span-2">
              <label class="mb-1 block text-xs font-medium text-slate-600">默认连接方式</label>
              <AppSelect
                v-model="importConn.mode"
                :options="[
                  { value: 'global', label: '跟随全局设置' },
                  { value: 'direct', label: '直连（不用代理）' },
                  { value: 'proxy', label: '独立代理' },
                ]"
              />
            </div>
          </div>

          <div v-if="importConn.mode === 'proxy'" class="surface-muted grid grid-cols-2 gap-2.5 p-3">
            <AppSelect
              v-model="importConn.proxy_type"
              :options="[
                { value: 'socks5', label: 'SOCKS5' },
                { value: 'http', label: 'HTTP' },
              ]"
            />
            <input v-model.number="importConn.port" type="number" class="input tabular-nums" placeholder="端口" />
            <input v-model="importConn.addr" class="input col-span-2" placeholder="代理 IP 或域名" />
            <input v-model="importConn.username" class="input" placeholder="用户名（可选）" />
            <input v-model="importConn.password" type="password" class="input" placeholder="密码（可选）" />
          </div>

          <label
            class="flex cursor-pointer items-center gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs text-[var(--ink-secondary)]"
          >
            <input v-model="importAutoAssignProxy" type="checkbox" />
            <span>导入后自动从代理资产池均衡分配健康节点（优先最少绑号 + 低延迟，池空时自动跳过）</span>
          </label>
        </div>

        <div class="mt-6 flex justify-end gap-2">
          <button class="btn" @click="showImport = false">关闭</button>
          <button
            class="btn btn-primary"
            :disabled="importing || (importTab === 'files' ? importFiles.length === 0 : !importStringText.trim())"
            @click="doImport"
          >
            {{ importing ? '导入校验中…' : '开始导入' }}
          </button>
        </div>
      </div>
    </div>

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
      @close="showProxyPool = false"
    />

    <!-- Batch Remark Modal -->
    <div v-if="showBatchRemark" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="showBatchRemark = false">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-slate-900">批量修改备注（已选 {{ selectedIds.size }} 个账号）</h3>
        <input
          v-model="batchRemarkDraft"
          class="input mt-3.5"
          placeholder="留空可批量清空备注（最多 100 字）"
          @keyup.enter="submitBatchRemark"
        />
        <div class="mt-5 flex justify-end gap-2">
          <button class="btn" @click="showBatchRemark = false">取消</button>
          <button class="btn btn-primary" :disabled="batchRemarkBusy" @click="submitBatchRemark">
            {{ batchRemarkBusy ? '保存中…' : '保存备注' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Remark Modal -->
    <div v-if="remarkAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="remarkAccount = null">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-slate-900">修改备注 · <span class="mono">{{ remarkAccount.phone }}</span></h3>
        <input v-model="remarkDraft" class="input mt-3.5" placeholder="留空可清除备注（最多 100 字）" @keyup.enter="saveRemark" />
        <div class="mt-5 flex justify-end gap-2">
          <button class="btn" @click="remarkAccount = null">取消</button>
          <button class="btn btn-primary" @click="saveRemark">保存</button>
        </div>
      </div>
    </div>

    <!-- Connection Modal -->
    <div v-if="connAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="connAccount = null">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-slate-900">单账号连接设置 · {{ accountLabel(connAccount) }}</h3>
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
              class="segmented-btn flex-1"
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
                :options="[
                  { value: 'socks5', label: 'SOCKS5' },
                  { value: 'http', label: 'HTTP CONNECT' },
                ]"
              />
              <input v-model.number="connDraft.port" type="number" class="input tabular-nums" placeholder="端口" />
            </div>
            <input v-model="connDraft.addr" class="input mono" placeholder="代理 IP 或域名，如 127.0.0.1" />
            <div class="grid grid-cols-2 gap-2.5">
              <input v-model="connDraft.username" class="input" placeholder="用户名（可选）" />
              <input v-model="connDraft.password" type="password" class="input" placeholder="密码（可选）" />
            </div>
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
              <CheckCircle2 v-if="connTestResult.ok" class="h-3.5 w-3.5 shrink-0 text-emerald-600" />
              <ShieldAlert v-else class="h-3.5 w-3.5 shrink-0 text-rose-600" />
              {{ connTestResult.message }}
            </span>
            <span v-if="connTestResult.latency_ms > 0" class="mono shrink-0 font-semibold">
              {{ connTestResult.latency_ms }} ms
            </span>
          </div>
        </div>
        <div class="mt-6 flex items-center justify-between gap-2">
          <button class="btn btn-sm" :disabled="connTesting" @click="testAccountConn">
            <Activity class="h-3.5 w-3.5" />
            {{ connTesting ? '测速中…' : '测试连通' }}
          </button>
          <div class="flex gap-2">
            <button class="btn" @click="connAccount = null">取消</button>
            <button class="btn btn-primary" @click="saveConnection">保存配置</button>
          </div>
        </div>
      </div>
    </div>

    <!-- SpamBot Reply Modal -->
    <div v-if="restrictionAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="restrictionAccount = null">
      <div class="modal-panel w-full max-w-lg p-6">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[15px] font-semibold text-slate-900">双向检测详情 · <span class="mono">{{ restrictionAccount.phone }}</span></h3>
          <span class="badge" :class="statusBadgeClass(restrictionAccount.restriction_status)">
            {{ restrictionAccount.restriction_status }}
          </span>
        </div>
        <p class="mt-1 text-xs text-slate-500">
          检测时间：{{ restrictionAccount.restriction_checked_at || '—' }} · {{ restrictionAccount.restriction_note }}
        </p>
        <div
          v-if="restrictionAccount.restriction_until"
          class="mt-2.5 rounded-[6px] bg-amber-50 px-3 py-2 text-xs text-amber-800 dark:bg-amber-500/15 dark:text-amber-200"
        >
          预计自动解限时间：<span class="mono font-semibold">{{ restrictionAccount.restriction_until }}</span>（到期后系统将自动发起 @SpamBot 复检）
        </div>
        <div class="surface-muted mt-3.5 max-h-72 overflow-y-auto whitespace-pre-wrap p-3.5 text-xs leading-relaxed text-slate-700">
          {{ restrictionAccount.restriction_raw || '（无回复原文）' }}
        </div>
        <div class="mt-5 flex justify-end">
          <button class="btn" @click="restrictionAccount = null">关闭</button>
        </div>
      </div>
    </div>

    <!-- Joined Groups & Mute/Archive Modal -->
    <div v-if="joinedAccount" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="joinedAccount = null">
      <div class="modal-panel flex max-h-[88dvh] w-full max-w-5xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15px] font-semibold text-slate-900">
              已加入群组 / 频道 · {{ accountLabel(joinedAccount) }}
            </h3>
            <p class="mt-0.5 text-xs text-slate-500">
              {{ joinedMeta?.note || '尚未读取' }}
              <span v-if="joinedMeta?.fetched_at" class="tabular-nums"> · 更新于 {{ joinedMeta.fetched_at }}</span>
            </p>
          </div>
          <div class="flex gap-2">
            <button class="btn btn-primary btn-sm" :disabled="joinedLoading" @click="refreshJoined">
              {{ joinedLoading ? '读取中…' : '刷新群组 / 频道' }}
            </button>
            <button class="btn btn-sm" @click="showExclEditor = !showExclEditor">全部静音并归档</button>
            <button class="btn btn-ghost btn-sm" @click="joinedAccount = null">关闭</button>
          </div>
        </div>

        <div v-if="showExclEditor" class="border-b border-[var(--line-subtle)] bg-[var(--accent-soft)] px-6 py-3.5">
          <div class="text-xs font-semibold text-slate-800">
            全部静音并归档 · 不归档排除链接（仍会静音，不移动归档位置；每行一个，不支持文件夹链接）
          </div>
          <textarea
            v-model="exclText"
            rows="3"
            class="textarea mono mt-2 text-xs"
            placeholder="@群组用户名 或 https://t.me/用户名 或私有邀请链接"
          ></textarea>
          <div class="mt-2.5 flex justify-end gap-2">
            <button class="btn btn-xs" @click="showExclEditor = false">收起</button>
            <button class="btn btn-primary btn-xs" @click="runMuteArchive(true)">保存排除设置并执行</button>
          </div>
        </div>

        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-2.5">
          <div class="relative">
            <Search class="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-slate-400" />
            <input v-model="joinedSearch" class="input !w-72 !pl-8" placeholder="搜索群名 / 群 ID / 公开链接…" />
          </div>
          <span class="tabular-nums text-xs text-slate-500">共 {{ filteredJoined.length }} 个群组 / 频道</span>
        </div>

        <div class="table-wrap flex-1 overflow-y-auto px-2 pb-2">
          <table class="data-table">
            <thead>
              <tr>
                <th>名称</th>
                <th>类型</th>
                <th>身份</th>
                <th>人数</th>
                <th>归档</th>
                <th>链接 / ID</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="filteredJoined.length === 0">
                <td colspan="6" class="py-10 text-center text-xs text-slate-400">暂无数据，请点击“刷新群组 / 频道”</td>
              </tr>
              <tr v-for="g in filteredJoined" :key="g.id">
                <td class="font-medium text-slate-900">{{ g.title }}</td>
                <td><span class="badge" :class="g.is_broadcast ? 'badge-blue' : 'badge-gray'">{{ g.group_type }}</span></td>
                <td>{{ g.role }}</td>
                <td class="tabular-nums">{{ g.participants_count ?? '—' }}</td>
                <td>{{ g.archived ? '是' : '否' }}</td>
                <td class="text-xs text-slate-500">
                  <div>{{ g.link || '私有（无公开链接）' }}</div>
                  <div class="mono text-[11px] text-slate-400">{{ g.id }}</div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <!-- Batch Proxy Speed Test Modal -->
    <div v-if="showBatchTest" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="showBatchTest = false">
      <div class="modal-panel flex max-h-[85dvh] w-full max-w-3xl flex-col overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-6 py-4">
          <div>
            <h3 class="text-[15.5px] font-semibold text-slate-900">批量代理连通性与延迟体检</h3>
            <p v-if="batchTestData" class="tabular-nums mt-0.5 text-xs text-slate-500">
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
            <button class="btn btn-xs" @click="showBatchTest = false">关闭</button>
          </div>
        </div>
        <div v-if="batchTesting" class="py-12 text-center text-xs text-slate-500">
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
                <td class="mono text-xs font-medium text-slate-800">{{ r.label }}</td>
                <td class="text-xs text-slate-600">{{ r.connection }}</td>
                <td>
                  <span class="badge" :class="r.ok ? 'badge-green' : 'badge-red'">
                    {{ r.ok ? '连通' : '失效' }}
                  </span>
                </td>
                <td class="mono tabular-nums text-xs">{{ r.ok ? `${r.latency_ms} ms` : '—' }}</td>
                <td class="text-xs text-slate-500">{{ r.message }}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>

    <!-- 分组标签单号 / 批量设置弹窗 -->
    <div v-if="showTagModal" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="showTagModal = false">
      <div class="modal-panel w-full max-w-md space-y-4 p-6">
        <div>
          <h3 class="text-[16px] font-semibold text-slate-900">
            {{ tagTargetAccount ? `编辑账号标签 · ${tagTargetAccount.phone}` : `批量设置账号标签（已选 ${selectedIds.size} 个）` }}
          </h3>
          <p class="mt-1 text-xs text-slate-500">
            使用逗号或换行分隔多个标签（例如：美国号, 养号池, 群发主力）。单号最多 12 个标签。
          </p>
        </div>

        <div v-if="!tagTargetAccount" class="segmented w-full">
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'add' }"
            @click="tagBatchMode = 'add'"
          >
            追加标签
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'set' }"
            @click="tagBatchMode = 'set'"
          >
            覆盖为指定
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'remove' }"
            @click="tagBatchMode = 'remove'"
          >
            移除指定
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'replace' }"
            @click="tagBatchMode = 'replace'"
          >
            标签流转
          </button>
        </div>

        <div v-if="!tagTargetAccount && tagBatchMode === 'replace'" class="space-y-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">
              第一步：移除旧标签（逗号分隔，如：新号, 养号期）
            </label>
            <input
              v-model="tagRemoveDraftText"
              class="input"
              placeholder="例如：新号, 待养号"
              @keyup.enter="submitTagsModal"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">
              第二步：追加新标签（逗号分隔，如：群发主力, 客服专号）
            </label>
            <input
              v-model="tagDraftText"
              class="input"
              placeholder="例如：群发主力"
              @keyup.enter="submitTagsModal"
            />
          </div>
          <p class="text-[11px] text-[var(--muted)]">
            一步完成号池生命周期流转（如「新号毕业 → 主力」），账号的其他既有标签保持不变。
          </p>
        </div>

        <div v-else>
          <label class="mb-1.5 block text-xs font-medium text-slate-600">标签列表</label>
          <input
            v-model="tagDraftText"
            class="input"
            placeholder="例如：北美号, 老号, 客服专号"
            @keyup.enter="submitTagsModal"
          />
        </div>

        <div v-if="allTagsWithCounts.length > 0" class="space-y-1.5">
          <div class="text-[11px] font-medium text-slate-500">
            {{
              !tagTargetAccount && tagBatchMode === 'replace'
                ? '点击「- 标签」填入移除框，「+ 标签」填入追加新标签框：'
                : '点击已有标签快速填入：'
            }}
          </div>
          <div class="flex flex-wrap gap-1.5">
            <template v-if="!tagTargetAccount && tagBatchMode === 'replace'">
              <button
                v-for="item in allTagsWithCounts"
                :key="`rm-${item.tag}`"
                type="button"
                class="cursor-pointer rounded-[4px] bg-rose-500/10 px-2 py-0.5 text-[11px] font-medium text-rose-700 hover:bg-rose-500/20 dark:text-rose-300"
                title="填入要移除的旧标签"
                @click="appendTagChipToDraft(item.tag, 'remove')"
              >
                - {{ item.tag }}
              </button>
              <button
                v-for="item in allTagsWithCounts"
                :key="`add-${item.tag}`"
                type="button"
                class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                title="填入要追加的新标签"
                @click="appendTagChipToDraft(item.tag, 'main')"
              >
                + {{ item.tag }}
              </button>
            </template>
            <template v-else>
              <button
                v-for="item in allTagsWithCounts"
                :key="item.tag"
                type="button"
                class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                @click="appendTagChipToDraft(item.tag, 'main')"
              >
                + {{ item.tag }}
              </button>
            </template>
          </div>
        </div>

        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="showTagModal = false">取消</button>
          <button class="btn btn-primary" :disabled="tagBusy" @click="submitTagsModal">
            {{ tagBusy ? '保存中…' : '确认保存' }}
          </button>
        </div>
      </div>
    </div>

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
      @click.self="showSpamAppeal = false"
    >
      <div class="modal-panel w-full max-w-lg space-y-3.5 p-6">
        <div class="flex items-center gap-2">
          <LifeBuoy class="h-4.5 w-4.5 text-amber-600" />
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            @SpamBot 批量自动申诉解封（已选 {{ selectedIds.size }} 个账号）
          </h3>
        </div>
        <p class="text-xs text-[var(--muted)]">
          自动依次向官方 <code>@SpamBot</code> 发送 <code>/start</code> → 点击申诉按钮（「This is a mistake / Yes / No! Never did that!」）→ 提交下方英文申诉理由并记录官方反馈，若账号实际无限制将自动跳过并刷新为无限制状态。
        </p>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">英文申诉理由正文</label>
          <textarea v-model="appealText" rows="4" class="textarea text-xs"></textarea>
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">账号间切换间隔（秒）</label>
          <input v-model.number="appealInterval" type="number" min="1" max="300" class="input !w-28 tabular-nums text-xs" />
        </div>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="showSpamAppeal = false">取消</button>
          <button class="btn btn-primary" :disabled="startingAppeal" @click="submitSpamAppeal">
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
      @click.self="showCleanDialogs = false"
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
            :options="[
              { value: 'deleted_users', label: '仅清理已注销账号（Deleted Account）' },
              { value: 'bots_only', label: '仅清理机器人会话（保留 @SpamBot）' },
              { value: 'private_all', label: '清理全部普通私聊（高危，保留 777000 / SpamBot）' },
            ]"
          />
        </div>
        <div>
          <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单账号最多清理会话数（1–500）</label>
          <input v-model.number="cleanMaxPerAccount" type="number" min="1" max="500" class="input !w-32 tabular-nums text-xs" />
        </div>
        <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink-secondary)]">
          <input v-model="cleanRevoke" type="checkbox" />
          <span>同时为对方删除聊天记录（Revoke，双边撤回）</span>
        </label>
        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" @click="showCleanDialogs = false">取消</button>
          <button class="btn btn-primary" :disabled="startingClean" @click="submitCleanDialogs">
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
            <h3 class="text-[15.5px] font-semibold text-slate-900">
              已导出 {{ exportedStringData.count }} 条 Telethon StringSession
            </h3>
            <p class="mt-0.5 text-xs text-slate-500">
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
