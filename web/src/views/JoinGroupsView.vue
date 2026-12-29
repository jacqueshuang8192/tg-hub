<script setup lang="ts">
/**
 * 批量加群视图：支持公开链接、私有邀请码、共享文件夹与主号群组同步，自动暂存草稿至 sessionStorage。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import { CalendarClock, ChevronDown, Copy, Database, FolderSync, RotateCcw, Search, SearchCheck, Sparkles, Trash2, Upload, UserPlus, Users, X } from 'lucide-vue-next'
import {
  accountLabel,
  api,
  buildStandbyTagOptions,
  canResumeTask,
  canRetryFailedTask,
  countStandbyReserveAccounts,
  extractTelegramUsername,
  isAccountRestricted,
  isAccountUnavailable,
  isTaskRunning,
  matchesAccountQuery,
  statusBadgeClass,
  type LinkPrecheckResponse,
} from '../api/client'
import AppSelect from '../components/AppSelect.vue'
import AccountTagQuickSelect from '../components/accounts/AccountTagQuickSelect.vue'
import {
  createDraftController,
  readSessionDraft,
  removeSessionDraft,
  writeSessionDraft,
} from '../composables/useSessionDraft'
import { useEscapeKey } from '../composables/useEscapeKey'
import { askConfirm, refreshSchedules, store, toast } from '../stores/app'

const DRAFT_KEY = 'tg_panel_draft_join'
const draftCtrl = createDraftController()
const initDraft = readSessionDraft(DRAFT_KEY)

// 顶部分段切换：批量加群 vs 批量拉人进群
const initialJoinTab = store.joinOpenTab || (store.inviteGroupDraftTargets ? 'invite' : 'join')
if (store.joinOpenTab) store.joinOpenTab = ''
const activeTab = ref<'join' | 'invite'>(initialJoinTab)

// 批量拉人进群表单状态
const inviteTaskName = ref('')
const inviteSelectedIds = ref<Set<string>>(new Set())
const joinAccountSearch = ref('')
const inviteAccountSearch = ref('')
const filteredJoinAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, joinAccountSearch.value)),
)
const filteredInviteAccounts = computed(() =>
  store.accounts.filter((a) => matchesAccountQuery(a, inviteAccountSearch.value)),
)
const inviteGroupLink = ref('')
const inviteTargetsText = ref(store.inviteGroupDraftTargets || '')
const inviteInterval = ref(20)
const inviteIntervalMax = ref<number | string>(40)
const inviteDailyLimit = ref(15)
const inviteStandbyTag = ref('')
const creatingInvite = ref(false)

const inviteStandbyTagOptions = computed(() =>
  buildStandbyTagOptions(store.accounts, store.role, store.allowedTags, '热备池：不启用'),
)
watch(
  inviteStandbyTagOptions,
  (opts) => {
    if (store.accounts.length === 0 && !store.authenticated) return
    if (inviteStandbyTag.value && !opts.some((o) => o.value === inviteStandbyTag.value)) {
      inviteStandbyTag.value = ''
    }
  },
  { immediate: true },
)

if (store.inviteGroupDraftTargets) {
  store.inviteGroupDraftTargets = ''
}

onMounted(() => {
  if (store.inviteGroupDraftTargets) {
    inviteTargetsText.value = store.inviteGroupDraftTargets
    store.inviteGroupDraftTargets = ''
    activeTab.value = 'invite'
  }
  loadDirCoverageMap()
})

watch(
  () => store.inviteGroupDraftTargets,
  (val) => {
    if (val) {
      inviteTargetsText.value = val
      store.inviteGroupDraftTargets = ''
      activeTab.value = 'invite'
    }
  },
)

watch(
  () => store.joinOpenTab,
  (tab) => {
    if (!tab) return
    activeTab.value = tab
    store.joinOpenTab = ''
  },
)

watch(
  () => store.joinGroupsDraftLinks,
  (val) => {
    if (val) {
      linksText.value = val
      store.joinGroupsDraftLinks = ''
      activeTab.value = 'join'
    }
  },
)

function extractInviteUsername(token: string): string | null {
  const u = extractTelegramUsername(token)
  return u ? `@${u}` : null
}

const parsedInviteStats = computed(() => {
  const seen = new Set<string>()
  const out: string[] = []
  let skipped = 0
  let duplicates = 0
  for (const segment of inviteTargetsText.value.split(/[\n,，;；]+/)) {
    const lineStripped = segment
      .trim()
      .replace(/^(?:[-*•·▪▫►▶]+|\d{1,4}\s*[.、)\]}）])\s*/, '')
    for (const raw of lineStripped.split(/\s+/)) {
      const cleaned = raw
        .replace(/^["'`(（<\[【]+|["'`)）>\]】.!！?？]+$/g, '')
        .trim()
      if (!cleaned) continue
      const uname = extractInviteUsername(cleaned)
      if (!uname) {
        skipped++
        continue
      }
      const k = uname.toLowerCase()
      if (seen.has(k)) {
        duplicates++
      } else {
        seen.add(k)
        out.push(uname)
      }
    }
  }
  return { targets: out, skipped, duplicates }
})

const parsedInviteTargets = computed(() => parsedInviteStats.value.targets)
const skippedInviteTokensCount = computed(() => parsedInviteStats.value.skipped)
const duplicateInviteTokensCount = computed(() => parsedInviteStats.value.duplicates)

function cleanInviteTargetsText() {
  const valid = parsedInviteTargets.value
  const removed = skippedInviteTokensCount.value + duplicateInviteTokensCount.value
  inviteTargetsText.value = valid.join('\n')
  toast(
    removed > 0
      ? `已清洗去重并保留 ${valid.length} 个有效 @用户名（移除 ${removed} 项重复/无效内容）`
      : '当前名单已干净无重复',
    removed > 0 ? 'success' : 'info',
  )
}

const invitePoolEstimate = computed(() => {
  const targetCount = parsedInviteTargets.value.length
  const accMap = new Map(store.accounts.map((a) => [a.id, a]))
  let healthySenders = 0
  let restrictedSenders = 0
  for (const id of inviteSelectedIds.value) {
    const a = accMap.get(id)
    if (!a || isAccountUnavailable(a.status)) continue
    healthySenders += 1
    if (isAccountRestricted(a.restriction_status)) restrictedSenders += 1
  }
  const taskLim = Math.max(0, Math.min(500, Math.floor(Number(inviteDailyLimit.value) || 0)))
  const globalLim = Math.max(0, Number(store.settings?.global_daily_invite_limit || 0))
  const effectivePerAcc =
    taskLim > 0 && globalLim > 0
      ? Math.min(taskLim, globalLim)
      : taskLim > 0
        ? taskLim
        : globalLim
  const dailyCap = effectivePerAcc > 0 ? effectivePerAcc * healthySenders : 0
  const minIv = Math.max(2, Number(inviteInterval.value) || 20)
  const rawMax =
    inviteIntervalMax.value === '' || inviteIntervalMax.value === null
      ? minIv
      : Number(inviteIntervalMax.value)
  const avgIv = Number.isFinite(rawMax) && rawMax > minIv ? (minIv + rawMax) / 2 : minIv
  const estSecs = Math.round(targetCount * avgIv)
  const estDuration =
    estSecs < 60
      ? `${estSecs} 秒`
      : estSecs < 3600
        ? `${Math.ceil(estSecs / 60)} 分钟`
        : `${(estSecs / 3600).toFixed(1)} 小时`
  const standbyReserve = countStandbyReserveAccounts(
    store.accounts,
    inviteStandbyTag.value,
    inviteSelectedIds.value,
  )
  return {
    targetCount,
    healthySenders,
    restrictedSenders,
    dailyCap,
    overCap: dailyCap > 0 && targetCount > dailyCap,
    estDuration,
    standbyTag: standbyReserve.tag,
    standbyDepleted: standbyReserve.depleted,
    standbyHealthy: standbyReserve.unassignedHealthy,
  }
})

const inviteTasks = computed(() => store.tasks.filter((t) => t.kind === 'invite_group'))

// 从 CRM 线索池按意向分/阶段/标签一键提取 @用户名
const showCrmPullBar = ref(false)
const crmPullMinScore = ref<number>(45)
const crmPullStatus = ref<'all' | 'new' | 'contacted' | 'replied' | 'converted'>('all')
const crmPullTag = ref('')
const pullingCrmLeads = ref(false)

async function pullInviteTargetsFromCrm() {
  if (pullingCrmLeads.value) return
  pullingCrmLeads.value = true
  try {
    const res = await api.listLeadPool({
      status: crmPullStatus.value === 'all' ? undefined : crmPullStatus.value,
      tag: crmPullTag.value.trim().replace(/^#+/, '') || undefined,
      require_username: true,
      limit: 1000,
    })
    if (isUnmounted) return
    const minScore = Math.max(0, Number(crmPullMinScore.value) || 0)
    const existingSet = new Set(parsedInviteTargets.value.map((u) => u.toLowerCase()))
    const added: string[] = []
    for (const lead of res.entries || []) {
      if (lead.status === 'ignored') continue
      if ((lead.intent_score ?? 0) < minScore) continue
      const u = extractInviteUsername(lead.username || '')
      if (!u) continue
      const key = u.toLowerCase()
      if (!existingSet.has(key)) {
        existingSet.add(key)
        added.push(u)
      }
    }
    if (added.length === 0) {
      toast('未从 CRM 线索池找到符合筛选条件的新增 @用户名线索', 'info')
    } else {
      const cur = inviteTargetsText.value.trim()
      inviteTargetsText.value = cur ? `${cur}\n${added.join('\n')}` : added.join('\n')
      showCrmPullBar.value = false
      toast(`已从 CRM 线索池提取并去重填入 ${added.length} 个高优 @用户名`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '从 CRM 线索池提取失败', 'error')
  } finally {
    if (!isUnmounted) pullingCrmLeads.value = false
  }
}

function toggleInviteAccount(id: string) {
  const next = new Set(inviteSelectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  inviteSelectedIds.value = next
}

async function createInviteTask() {
  if (creatingInvite.value) return
  const ids = Array.from(inviteSelectedIds.value)
  if (ids.length === 0) return toast('请先选择至少一个执行拉人的账号（需已在目标群内）', 'error')
  if (!inviteGroupLink.value.trim()) return toast('请填写目标群组链接或 @群用户名', 'error')
  if (parsedInviteTargets.value.length === 0) {
    return toast('请粘贴至少一个被邀请用户的 @username 或 t.me/username 链接（不支持纯数字 ID）', 'error')
  }
  const rawIvVal = inviteInterval.value as number | string
  if (rawIvVal === '' || rawIvVal === null || rawIvVal === undefined) {
    return toast('请填写拉人基础间隔（2–3600 秒）', 'error')
  }
  const rawIv = Number(rawIvVal)
  if (!Number.isFinite(rawIv) || rawIv < 2 || rawIv > 3600) {
    return toast('拉人基础间隔需在 2–3600 秒之间', 'error')
  }
  const baseIv = Math.floor(rawIv)
  const maxVal =
    inviteIntervalMax.value === '' || inviteIntervalMax.value === null
      ? null
      : Number(inviteIntervalMax.value)
  if (maxVal !== null) {
    if (!Number.isFinite(maxVal) || maxVal < 0 || maxVal > 3600) {
      return toast('拉人间隔随机上限需在 0–3600 秒之间（留空表示固定间隔）', 'error')
    }
    if (maxVal > 0 && Math.floor(maxVal) < baseIv) {
      return toast('拉人间隔随机上限不能小于基础间隔', 'error')
    }
  }
  const safeDailyLimit = Math.max(0, Math.min(500, Math.floor(Number(inviteDailyLimit.value) || 0)))
  creatingInvite.value = true
  try {
    const ok = await askConfirm({
      title: '确认启动批量拉人进群任务',
      message: `拉人号池：${ids.length} 个账号（遇 PEER_FLOOD 自动轮转下一健康号）\n目标群组：${inviteGroupLink.value.trim()}\n待邀请名单：${parsedInviteTargets.value.length} 人（用户隐私限制或已在群自动跳过）\n单号日拉人上限：${safeDailyLimit > 0 ? `${safeDailyLimit} 人` : '沿用全局护栏'}`,
      confirmText: '开始拉人进群',
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选拉人账号均已被移除，任务已取消', 'info')
      return
    }
    const task = await api.startInviteTask({
      name: inviteTaskName.value.trim() || undefined,
      account_ids: liveIds,
      group_link: inviteGroupLink.value.trim(),
      targets: parsedInviteTargets.value,
      interval: baseIv,
      interval_max: maxVal !== null && maxVal > 0 ? Math.floor(maxVal) : null,
      daily_limit_per_account: safeDailyLimit,
      standby_tag: inviteStandbyTag.value,
    })
    if (isUnmounted) return
    inviteTaskName.value = ''
    toast('批量拉人进群任务已启动', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建拉人任务失败', 'error')
  } finally {
    if (!isUnmounted) creatingInvite.value = false
  }
}

const selectedIds = ref<Set<string>>(
  new Set(Array.isArray(initDraft.selectedIds) ? initDraft.selectedIds : []),
)

function consumePreselectedJoinAccounts() {
  const handoff = store.preselectedAccounts
  if (!handoff || handoff.target !== 'join') return
  store.preselectedAccounts = null
  const valid = new Set(store.accounts.map((a) => a.id))
  const picked = handoff.ids.filter((id) => valid.has(id))
  if (picked.length > 0) {
    selectedIds.value = new Set(picked)
    activeTab.value = 'join'
    toast(`已从账号管理带入 ${picked.length} 个账号`, 'success')
  }
}
consumePreselectedJoinAccounts()
watch(
  () => store.preselectedAccounts,
  () => consumePreselectedJoinAccounts(),
)
const taskName = ref<string>(typeof initDraft.taskName === 'string' ? initDraft.taskName : '')
const linksText = ref<string>(
  store.joinGroupsDraftLinks || (typeof initDraft.linksText === 'string' ? initDraft.linksText : ''),
)
if (store.joinGroupsDraftLinks) {
  store.joinGroupsDraftLinks = ''
  activeTab.value = 'join'
}
const groupInterval = ref<number>(
  typeof initDraft.groupInterval === 'number'
    ? initDraft.groupInterval
    : (store.settings?.group_interval ?? 10),
)
const groupIntervalMax = ref<number | string>(
  initDraft.groupIntervalMax !== undefined
    ? initDraft.groupIntervalMax
    : (store.settings?.group_interval_max ?? ''),
)
const accountInterval = ref<number>(
  typeof initDraft.accountInterval === 'number'
    ? initDraft.accountInterval
    : (store.settings?.account_interval ?? 3),
)
const concurrency = ref<number>(
  typeof initDraft.concurrency === 'number' ? initDraft.concurrency : 1,
)
const dailyLimitPerAccount = ref<number>(
  typeof initDraft.dailyLimitPerAccount === 'number' ? initDraft.dailyLimitPerAccount : 0,
)
const shuffleTargets = ref<boolean>(Boolean(initDraft.shuffleTargets))
const autoMuteArchive = ref<boolean>(Boolean(initDraft.autoMuteArchive))
const parseInfo = ref<{ count: number; folder_count: number } | null>(null)

watch(
  [
    selectedIds,
    taskName,
    linksText,
    groupInterval,
    groupIntervalMax,
    accountInterval,
    concurrency,
    dailyLimitPerAccount,
    shuffleTargets,
    autoMuteArchive,
  ],
  () => {
    if (draftCtrl.isSuppressed()) return
    writeSessionDraft(DRAFT_KEY, {
      selectedIds: Array.from(selectedIds.value),
      taskName: taskName.value,
      linksText: linksText.value,
      groupInterval: groupInterval.value,
      groupIntervalMax: groupIntervalMax.value,
      accountInterval: accountInterval.value,
      concurrency: concurrency.value,
      dailyLimitPerAccount: dailyLimitPerAccount.value,
      shuffleTargets: shuffleTargets.value,
      autoMuteArchive: autoMuteArchive.value,
    })
  },
)

const showSyncModal = ref(false)
const showJoinToolsMenu = ref(false)
const joinLinksFileInput = ref<HTMLInputElement | null>(null)
const syncMasterId = ref('')
const syncIncludeChannels = ref(false)
const syncLoading = ref(false)
const syncExcludeMasterId = ref('')
const organizing = ref(false)
const creating = ref(false)

// 批量链接预检验活状态
const precheckProbeAccountId = ref('')
const prechecking = ref(false)
// Telegram 全网公开群/频道关键词发现
const showDiscoverPanel = ref(false)
const discoverQuery = ref('')
const discoverBusy = ref(false)
let discoverSeq = 0
let isUnmounted = false
const activeReaders = new Set<FileReader>()

onBeforeUnmount(() => {
  isUnmounted = true
  discoverSeq += 1
  precheckSeq += 1
  for (const r of activeReaders) {
    try {
      r.abort()
    } catch {
      /* ignore */
    }
  }
  activeReaders.clear()
})
const discoverItems = ref<
  {
    id: number
    title: string
    username: string
    link: string
    entity_type: string
    participants_count: number | null
    is_broadcast: boolean
    is_forum: boolean
    already_joined: boolean
    verified: boolean
  }[]
>([])
const discoverChecked = ref<Set<string>>(new Set())
const discoverSkipChannels = ref(false)

const filteredDiscoverItems = computed(() =>
  discoverSkipChannels.value
    ? discoverItems.value.filter((i) => !i.is_broadcast)
    : discoverItems.value,
)

async function runDiscoverPublicGroups() {
  if (discoverBusy.value) return
  const q = discoverQuery.value.trim()
  if (q.length < 2) return toast('请输入至少 2 个字的行业或主题关键词', 'info')
  const probeAcc =
    healthyAccounts.value.find((a) => selectedIds.value.has(a.id)) || healthyAccounts.value[0]
  if (!probeAcc) return toast('请先导入或修复至少一个可用健康账号作为探测号', 'error')
  const seq = ++discoverSeq
  discoverBusy.value = true
  try {
    const res = await api.searchPublicGroups(probeAcc.id, q, 30)
    if (isUnmounted || seq !== discoverSeq) return
    discoverItems.value = res.items || []
    discoverChecked.value = new Set(
      discoverItems.value.filter((i) => !i.already_joined).map((i) => i.link),
    )
    if (discoverItems.value.length === 0) {
      toast(`未检索到与「${q}」相关的公开群组或频道，请换个英文/行业词重试`, 'info')
    } else {
      toast(`已通过 ${res.account_label} 发现 ${discoverItems.value.length} 个公开群/频道`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted && seq === discoverSeq) toast(e?.message || '全网公开群检索失败', 'error')
  } finally {
    if (!isUnmounted && seq === discoverSeq) discoverBusy.value = false
  }
}

async function runDiscoverSimilarChannels() {
  if (discoverBusy.value) return
  const probeAcc =
    healthyAccounts.value.find((a) => selectedIds.value.has(a.id)) || healthyAccounts.value[0]
  if (!probeAcc) return toast('请先导入或修复至少一个可用健康账号作为探测号', 'error')
  const seed = discoverQuery.value.trim()
  const seq = ++discoverSeq
  discoverBusy.value = true
  try {
    const res = await api.getChannelRecommendations(
      probeAcc.id,
      seed ? { username: seed } : undefined,
    )
    if (isUnmounted || seq !== discoverSeq) return
    discoverItems.value = res.items || []
    discoverChecked.value = new Set(
      discoverItems.value.filter((i) => !i.already_joined).map((i) => i.link),
    )
    if (discoverItems.value.length === 0) {
      toast(
        seed
          ? `暂未获取到与「${seed}」相似的推荐频道，请确认其为公开广播频道 @username`
          : '该探测号暂无个性化推荐频道，可输入任意公开频道 @username 进行相似裂变',
        'info',
      )
    } else {
      toast(
        `已通过 Telegram 官方相似图谱发现 ${discoverItems.value.length} 个同类频道`,
        'success',
      )
    }
  } catch (e: any) {
    if (!isUnmounted && seq === discoverSeq) toast(e?.message || '获取相似频道推荐失败', 'error')
  } finally {
    if (!isUnmounted && seq === discoverSeq) discoverBusy.value = false
  }
}

function toggleDiscoverLink(link: string) {
  const next = new Set(discoverChecked.value)
  if (next.has(link)) next.delete(link)
  else next.add(link)
  discoverChecked.value = next
}

function appendDiscoveredLinksToInput() {
  const picked = filteredDiscoverItems.value
    .filter((i) => discoverChecked.value.has(i.link))
    .map((i) => i.link)
  if (picked.length === 0) return toast('请先勾选至少一个要带入的公开群/频道', 'info')
  const existing = linksText.value
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
  const merged = Array.from(new Set([...existing, ...picked]))
  linksText.value = merged.join('\n')
  markLinksMutated()
  toast(`已将 ${picked.length} 条公开群/频道链接带入下方待加列表`, 'success')
}
const precheckResult = ref<LinkPrecheckResponse | null>(null)
let linksVersion = 0
let precheckSeq = 0

/** 本地跨账号公开群覆盖索引 (`username_lower` -> 已加该群的 `account_id` 集合)，用于加群前零延迟防重复加群与防多号撞群。 */
const dirCoverageByUsername = ref<Map<string, Set<string>>>(new Map())

interface InviteDirGroupInfo {
  group_id: number
  title: string
  username: string
  member_account_ids: string[]
}
const dirInviteGroups = ref<InviteDirGroupInfo[]>([])
const inviteGroupQuickPick = ref('')

const inviteGroupQuickOptions = computed(() => [
  { value: '', label: '从已有群组快选…' },
  ...dirInviteGroups.value.slice(0, 60).map((g) => ({
    value: g.username ? `@${g.username}` : String(g.group_id),
    label: `${g.title}${g.username ? ` (@${g.username})` : ''} · ${g.member_account_ids.length}号`,
  })),
])

const matchedInviteDirGroup = computed<InviteDirGroupInfo | null>(() => {
  const raw = inviteGroupLink.value.trim()
  if (!raw || dirInviteGroups.value.length === 0) return null
  const pub = extractPublicUsernameForDedup(raw)
  if (pub) {
    const byUname = dirInviteGroups.value.find((g) => g.username.toLowerCase() === pub)
    if (byUname) return byUname
  }
  const num = Number(raw)
  if (Number.isFinite(num) && num !== 0) {
    return dirInviteGroups.value.find((g) => g.group_id === num) || null
  }
  return null
})

const matchedInviteHealthyMemberIds = computed<string[]>(() => {
  const g = matchedInviteDirGroup.value
  if (!g) return []
  const healthySet = new Set(
    store.accounts.filter((a) => !isAccountUnavailable(a.status)).map((a) => a.id),
  )
  return g.member_account_ids.filter((id) => healthySet.has(id))
})

const selectedInviteNotInGroupCount = computed(() => {
  const g = matchedInviteDirGroup.value
  if (!g || inviteSelectedIds.value.size === 0) return 0
  const memSet = new Set(g.member_account_ids)
  let miss = 0
  for (const id of inviteSelectedIds.value) {
    if (!memSet.has(id)) miss += 1
  }
  return miss
})

function pickInviteGroupFromDirectory(val: string) {
  inviteGroupQuickPick.value = ''
  if (!val) return
  inviteGroupLink.value = val
  const healthyIds = matchedInviteHealthyMemberIds.value
  if (healthyIds.length > 0 && inviteSelectedIds.value.size === 0) {
    inviteSelectedIds.value = new Set(healthyIds)
    toast(`已填入目标群并自动勾选群内 ${healthyIds.length} 个健康账号`, 'success')
  }
}

function selectOnlyJoinedInviteAccounts() {
  const healthyIds = matchedInviteHealthyMemberIds.value
  if (healthyIds.length === 0) {
    return toast('该群暂无已记录的健康成员账号，请先刷新账号群缓存', 'info')
  }
  inviteSelectedIds.value = new Set(healthyIds)
  toast(`已精准切换为该群内 ${healthyIds.length} 个健康成员账号`, 'success')
}

function loadDirCoverageMap() {
  api
    .listGroupDirectory()
    .then((res) => {
      if (isUnmounted) return
      const m = new Map<string, Set<string>>()
      const inviteList: InviteDirGroupInfo[] = []
      for (const e of res.entries || []) {
        const cleanUname = (e.username || '').trim().replace(/^@+/, '')
        const u = cleanUname.toLowerCase()
        const accIds = (e.covered_accounts || []).map((c) => c.account_id)
        if (!e.is_broadcast && accIds.length > 0) {
          inviteList.push({
            group_id: e.group_id,
            title: e.title || `群 ${e.group_id}`,
            username: cleanUname,
            member_account_ids: Array.from(new Set(accIds)),
          })
        }
        if (!u) continue
        const set = m.get(u) || new Set<string>()
        for (const aid of accIds) {
          set.add(aid)
        }
        m.set(u, set)
      }
      inviteList.sort((a, b) => b.member_account_ids.length - a.member_account_ids.length)
      dirInviteGroups.value = inviteList
      dirCoverageByUsername.value = m
    })
    .catch(() => {})
}

function extractPublicUsernameForDedup(rawLine: string): string {
  let s = rawLine.trim()
  if (!s) return ''
  s = s.replace(/^https?:\/\/(?:www\.)?(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  s = s.replace(/^(?:t\.me|telegram\.me)\/(?:s\/)?/i, '')
  const token = s.replace(/^@+/, '').split(/[/?#\s,，;；]+/)[0]?.trim() || ''
  if (!token || token.startsWith('+') || token.toLowerCase() === 'joinchat' || token.toLowerCase() === 'addlist') {
    return ''
  }
  if (!/^[A-Za-z][A-Za-z0-9_]{3,31}$/.test(token)) return ''
  return token.toLowerCase()
}

const joinLinkCoverageAudit = computed(() => {
  const covMap = dirCoverageByUsername.value
  if (covMap.size === 0 || !linksText.value.trim()) {
    return { alreadyCoveredCount: 0, allSelectedJoinedCount: 0 }
  }
  const selIds = Array.from(selectedIds.value)
  let alreadyCoveredCount = 0
  let allSelectedJoinedCount = 0
  for (const line of linksText.value.split('\n')) {
    const u = extractPublicUsernameForDedup(line)
    if (!u) continue
    const holders = covMap.get(u)
    if (!holders || holders.size === 0) continue
    alreadyCoveredCount += 1
    if (selIds.length > 0 && selIds.every((id) => holders.has(id))) {
      allSelectedJoinedCount += 1
    }
  }
  return { alreadyCoveredCount, allSelectedJoinedCount }
})

function pruneCoveredJoinLinks(mode: 'any_covered' | 'all_selected_joined') {
  const covMap = dirCoverageByUsername.value
  const selIds = Array.from(selectedIds.value)
  const lines = linksText.value.split('\n')
  const kept: string[] = []
  let removed = 0
  for (const line of lines) {
    const u = extractPublicUsernameForDedup(line)
    const holders = u ? covMap.get(u) : undefined
    const shouldDrop =
      holders && holders.size > 0
        ? mode === 'any_covered'
          ? true
          : selIds.length > 0 && selIds.every((id) => holders.has(id))
        : false
    if (shouldDrop) {
      removed += 1
    } else if (line.trim()) {
      kept.push(line)
    }
  }
  if (removed > 0) {
    linksText.value = kept.join('\n')
    markLinksMutated()
    toast(
      mode === 'any_covered'
        ? `已剔除 ${removed} 个号池中已有账号覆盖的公开群链接，避免多号扎堆撞群`
        : `已剔除 ${removed} 个当前所选账号均已加入的冗余群链接，节省加群配额`,
      'success',
    )
  }
}

function markLinksMutated() {
  linksVersion++
  precheckSeq++
  prechecking.value = false
  parseInfo.value = null
  precheckResult.value = null
}

// 定时加群计划弹窗状态
const showSchedModal = ref(false)
const schedName = ref('每日分批自动加群')
const schedKind = ref<'daily' | 'once'>('daily')
const schedDailyTime = ref('10:00')
const schedRunAt = ref('')
const schedJitter = ref(15)
const schedWeekdays = ref<number[]>([])
const schedAccountTags = ref('')
const savingSched = ref(false)

const healthyAccounts = computed(() => store.accounts.filter((a) => !isAccountUnavailable(a.status)))

useEscapeKey(
  () => Boolean(showJoinToolsMenu.value || showSyncModal.value || showSchedModal.value),
  () => {
    if (showJoinToolsMenu.value) showJoinToolsMenu.value = false
    else if (showSyncModal.value && !syncLoading.value) showSyncModal.value = false
    else if (showSchedModal.value && !savingSched.value) showSchedModal.value = false
  },
)
const isAccountScoped = computed(
  () => store.role !== 'admin' && store.allowedTags.length > 0,
)

const availableTags = computed(() => {
  if (isAccountScoped.value) {
    return [...store.allowedTags].sort()
  }
  const s = new Set<string>()
  for (const a of store.accounts) {
    for (const t of a.tags || []) {
      const v = t.trim()
      if (v) s.add(v)
    }
  }
  return Array.from(s).sort()
})

/** 同步裁剪从草稿恢复或已删除的账号勾选 ID，避免幽灵计数和提交已删账号。 */
watch(
  () => store.accounts,
  (accs) => {
    if (accs.length === 0 && !store.authenticated) return
    const valid = new Set(accs.map((a) => a.id))
    let changed = false
    const next = new Set<string>()
    for (const id of selectedIds.value) {
      if (valid.has(id)) next.add(id)
      else changed = true
    }
    if (changed) selectedIds.value = next
    if (inviteSelectedIds.value.size > 0) {
      const nextInvite = new Set(Array.from(inviteSelectedIds.value).filter((id) => valid.has(id)))
      if (nextInvite.size !== inviteSelectedIds.value.size) inviteSelectedIds.value = nextInvite
    }
    if (syncExcludeMasterId.value && !valid.has(syncExcludeMasterId.value)) {
      syncExcludeMasterId.value = ''
    }
    if (syncMasterId.value && !valid.has(syncMasterId.value)) {
      syncMasterId.value = ''
    }
    if (precheckProbeAccountId.value && !valid.has(precheckProbeAccountId.value)) {
      precheckProbeAccountId.value = ''
    }
  },
  { immediate: true },
)

function toggleAccount(id: string) {
  const next = new Set(selectedIds.value)
  if (next.has(id)) next.delete(id)
  else next.add(id)
  selectedIds.value = next
}

function selectAllAccounts() {
  const candidates = filteredJoinAccounts.value.filter((a) => a.id !== syncExcludeMasterId.value)
  const healthy = candidates.filter((a) => !isAccountUnavailable(a.status))
  const list = healthy.length > 0 ? healthy : candidates
  selectedIds.value = new Set(list.map((a) => a.id))
}

function selectAllInviteHealthyAccounts() {
  const healthy = filteredInviteAccounts.value.filter((a) => !isAccountUnavailable(a.status))
  inviteSelectedIds.value = new Set(healthy.map((a) => a.id))
}

function onLoadLinksFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f || organizing.value || prechecking.value || creating.value) return
  if (f.size > 2 * 1024 * 1024) {
    return toast('群链接文件不能超过 2 MB', 'error')
  }
  const reader = new FileReader()
  activeReaders.add(reader)
  reader.onload = () => {
    activeReaders.delete(reader)
    if (isUnmounted) return
    const content = typeof reader.result === 'string' ? reader.result : ''
    linksText.value = linksText.value.trim()
      ? `${linksText.value.trim()}\n${content}`
      : content
    markLinksMutated()
    toast(`已载入群链接文件 ${f.name}，可点击「整理去重」标准化`, 'info')
  }
  reader.onerror = () => {
    activeReaders.delete(reader)
    if (!isUnmounted) toast(`读取群链接文件「${f.name}」失败，请确认文件可读`, 'error')
  }
  reader.onabort = () => {
    activeReaders.delete(reader)
  }
  reader.readAsText(f)
}

function onLoadInviteFile(e: Event) {
  const input = e.target as HTMLInputElement
  const f = input.files?.[0]
  input.value = ''
  if (!f || creatingInvite.value) return
  if (f.size > 2 * 1024 * 1024) {
    return toast('拉人名单文件不能超过 2 MB', 'error')
  }
  const reader = new FileReader()
  activeReaders.add(reader)
  reader.onload = () => {
    activeReaders.delete(reader)
    if (isUnmounted) return
    const content = typeof reader.result === 'string' ? reader.result : ''
    inviteTargetsText.value = inviteTargetsText.value.trim()
      ? `${inviteTargetsText.value.trim()}\n${content}`
      : content
    toast(`已载入待拉人名单 ${f.name}（已识别 ${parsedInviteTargets.value.length} 人）`, 'info')
  }
  reader.onerror = () => {
    activeReaders.delete(reader)
    if (!isUnmounted) toast(`读取拉人名单文件「${f.name}」失败，请确认文件可读`, 'error')
  }
  reader.onabort = () => {
    activeReaders.delete(reader)
  }
  reader.readAsText(f)
}

async function organizeLinks() {
  if (organizing.value) return
  if (!linksText.value.trim()) return toast('请先粘贴群组或频道链接', 'error')
  const reqVersion = linksVersion
  organizing.value = true
  try {
    const res = await api.parseLinks(linksText.value)
    if (isUnmounted || reqVersion !== linksVersion) return
    linksText.value = res.formatted
    markLinksMutated()
    parseInfo.value = { count: res.count, folder_count: res.folder_count }
    toast(`整理完成：共 ${res.count} 个去重目标（含 ${res.folder_count} 个共享文件夹）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '整理链接失败', 'error')
  } finally {
    if (!isUnmounted) organizing.value = false
  }
}

async function runPrecheckLinks() {
  if (prechecking.value) return
  if (!linksText.value.trim()) return toast('请先粘贴待检测的群组或频道链接', 'error')
  let probeId = precheckProbeAccountId.value
  if (!probeId || !healthyAccounts.value.some((a) => a.id === probeId)) {
    const firstSelected = Array.from(selectedIds.value).find((id) =>
      healthyAccounts.value.some((a) => a.id === id),
    )
    probeId = firstSelected || healthyAccounts.value[0]?.id || ''
    precheckProbeAccountId.value = probeId
  }
  if (!probeId) return toast('当前没有可用的健康账号用于探测验活', 'error')
  const reqVersion = linksVersion
  const reqSeq = ++precheckSeq
  const snapshot = linksText.value
  prechecking.value = true
  try {
    const res = await api.precheckGroupLinks(probeId, snapshot)
    if (isUnmounted || reqSeq !== precheckSeq || reqVersion !== linksVersion) return
    precheckResult.value = res
    toast(
      `验活完成：有效 ${res.valid_count} / 总 ${res.total}（失效 ${res.invalid_count}，频道 ${res.channel_count}，需审批 ${res.approval_count}）`,
      res.invalid_count > 0 ? 'info' : 'success',
    )
  } catch (e: any) {
    if (!isUnmounted && reqSeq === precheckSeq) toast(e?.message || '批量验活失败', 'error')
  } finally {
    if (!isUnmounted && reqSeq === precheckSeq) prechecking.value = false
  }
}

function filterPrecheckedLinks(opts: { dropChannels?: boolean; dropApproval?: boolean }) {
  if (!precheckResult.value) return
  const kept = precheckResult.value.items.filter((it) => {
    const valid =
      it.status === 'ok' || it.status === 'already_joined' || it.status === 'approval_required'
    if (!valid) return false
    if (opts.dropChannels && it.is_broadcast) return false
    if (opts.dropApproval && it.request_needed) return false
    return true
  })
  const removed = precheckResult.value.items.length - kept.length
  linksText.value = kept.map((it) => it.link).join('\n')
  linksVersion++
  parseInfo.value = null
  precheckResult.value = {
    ...precheckResult.value,
    items: kept,
    total: kept.length,
    valid_count: kept.length,
    invalid_count: 0,
    channel_count: kept.filter((i) => i.is_broadcast).length,
    approval_count: kept.filter((i) => i.request_needed).length,
  }
  toast(`已剔除 ${removed} 条目标，保留 ${kept.length} 条可用链接`, 'success')
}

function precheckStatusBadge(status: string): string {
  if (status === 'ok') return 'badge-green'
  if (status === 'already_joined') return 'badge-blue'
  if (status === 'approval_required') return 'badge-amber'
  return 'badge-red'
}

function precheckStatusText(status: string): string {
  if (status === 'ok') return '可加入'
  if (status === 'already_joined') return '探测号已在内'
  if (status === 'approval_required') return '需审批'
  if (status === 'paid') return '付费频道'
  if (status === 'invalid') return '已失效'
  return '探测异常'
}

function validateJoinIntervals():
  | { ok: true; groupIv: number; groupIvMax: number | null; accIv: number }
  | { ok: false; error: string } {
  const rawGVal = groupInterval.value as number | string
  if (rawGVal === '' || rawGVal === null || rawGVal === undefined) {
    return { ok: false, error: '请填写单群间隔（0–3600 秒）' }
  }
  const rawG = Number(rawGVal)
  if (!Number.isFinite(rawG) || rawG < 0 || rawG > 3600) {
    return { ok: false, error: '单群间隔需在 0–3600 秒之间' }
  }
  const groupIv = Math.floor(rawG)
  const rawMax =
    groupIntervalMax.value === '' || groupIntervalMax.value === null
      ? null
      : Number(groupIntervalMax.value)
  if (rawMax !== null) {
    if (!Number.isFinite(rawMax) || rawMax < 0 || rawMax > 3600) {
      return { ok: false, error: '加群随机上限需在 0–3600 秒之间（留空表示固定间隔）' }
    }
    if (rawMax > 0 && Math.floor(rawMax) < groupIv) {
      return { ok: false, error: '加群随机上限不能小于基础加群间隔' }
    }
  }
  const rawAccVal = accountInterval.value as number | string
  if (rawAccVal === '' || rawAccVal === null || rawAccVal === undefined) {
    return { ok: false, error: '请填写账号切换间隔（0–3600 秒）' }
  }
  const rawAcc = Number(rawAccVal)
  if (!Number.isFinite(rawAcc) || rawAcc < 0 || rawAcc > 3600) {
    return { ok: false, error: '账号切换间隔需在 0–3600 秒之间' }
  }
  return {
    ok: true,
    groupIv,
    groupIvMax: rawMax !== null && rawMax > 0 ? Math.floor(rawMax) : null,
    accIv: Math.floor(rawAcc),
  }
}

function openScheduleModal() {
  if (!linksText.value.trim()) return toast('请先填写目标群组/频道链接', 'error')
  const checked = validateJoinIntervals()
  if (!checked.ok) return toast(checked.error, 'error')
  if (taskName.value.trim()) schedName.value = taskName.value.trim()
  const existingRunTs = schedRunAt.value ? new Date(schedRunAt.value).getTime() : NaN
  if (!schedRunAt.value || !Number.isFinite(existingRunTs) || existingRunTs <= Date.now()) {
    const next = new Date(Date.now() + 30 * 60000)
    const pad = (n: number) => String(n).padStart(2, '0')
    schedRunAt.value = `${next.getFullYear()}-${pad(next.getMonth() + 1)}-${pad(next.getDate())}T${pad(next.getHours())}:${pad(next.getMinutes())}`
  }
  showSchedModal.value = true
}

function toggleSchedWeekday(d: number) {
  if (schedWeekdays.value.includes(d)) {
    schedWeekdays.value = schedWeekdays.value.filter((x) => x !== d)
  } else {
    schedWeekdays.value = [...schedWeekdays.value, d].sort((a, b) => a - b)
  }
}

function toggleSchedTagChip(tag: string) {
  const cleanTag = tag.trim().replace(/^#+/, '').trim()
  if (!cleanTag) return
  const list = schedAccountTags.value
    .split(/[,，\s]+/)
    .map((s) => s.trim().replace(/^#+/, '').trim())
    .filter(Boolean)
  const idx = list.findIndex((x) => x.toLowerCase() === cleanTag.toLowerCase())
  if (idx >= 0) list.splice(idx, 1)
  else list.push(cleanTag)
  schedAccountTags.value = list.join(', ')
}

async function saveJoinSchedule() {
  if (savingSched.value) return
  if (!schedName.value.trim()) return toast('请填写定时计划名称', 'error')
  if (!linksText.value.trim()) return toast('请先填写目标链接', 'error')
  const rawTagsText = schedAccountTags.value.trim()
  const tags = Array.from(
    new Set(
      rawTagsText
        .split(/[,，\s]+/)
        .map((s) => s.trim().replace(/^#+/, '').trim())
        .filter(Boolean),
    ),
  )
  if (rawTagsText.length > 0 && tags.length === 0) {
    return toast('动态分组标签格式无效（不可仅填写 # 或分隔符）；如按已选账号执行请清空标签框', 'error')
  }
  const aliveIds = new Set(store.accounts.map((a) => a.id))
  const ids = Array.from(selectedIds.value).filter(
    (id) => id !== syncExcludeMasterId.value && aliveIds.has(id),
  )
  if (tags.length === 0 && ids.length === 0) {
    return toast('请勾选加群账号，或在下方填写动态分组标签', 'error')
  }
  if (schedKind.value === 'once') {
    if (!schedRunAt.value.trim()) {
      return toast('请选择单次定时执行的具体日期和时间', 'error')
    }
    const runTs = new Date(schedRunAt.value).getTime()
    if (!Number.isFinite(runTs) || runTs <= Date.now()) {
      return toast('单次定时执行时间必须晚于当前时间', 'error')
    }
  }
  if (schedKind.value === 'daily' && !schedDailyTime.value.trim()) {
    return toast('请选择每日定时触发时间', 'error')
  }
  const checked = validateJoinIntervals()
  if (!checked.ok) return toast(checked.error, 'error')
  savingSched.value = true
  try {
    const parsed = await api.parseLinks(linksText.value)
    if (isUnmounted) return
    linksText.value = parsed.formatted
    markLinksMutated()
    const jitter =
      schedKind.value === 'daily'
        ? Math.max(0, Math.min(180, Math.floor(Number(schedJitter.value) || 0)))
        : 0
    await api.saveSchedule({
      name: schedName.value.trim(),
      job_type: 'join_groups',
      schedule_kind: schedKind.value,
      daily_time: schedKind.value === 'daily' ? schedDailyTime.value : '',
      run_at: schedKind.value === 'once' ? schedRunAt.value.replace('T', ' ') : '',
      enabled: true,
      payload: {
        account_ids: tags.length > 0 ? [] : ids,
        account_tags: tags,
        targets: parsed.targets,
        group_interval: checked.groupIv,
        group_interval_max: checked.groupIvMax,
        account_interval: checked.accIv,
        concurrency: Math.max(1, Math.min(5, Math.floor(Number(concurrency.value) || 1))),
        daily_limit_per_account: Math.max(0, Math.min(1000, Math.floor(Number(dailyLimitPerAccount.value) || 0))),
        shuffle_targets: shuffleTargets.value,
        auto_mute_archive: autoMuteArchive.value,
        jitter_minutes: jitter,
        weekdays: schedKind.value === 'daily' ? [...schedWeekdays.value] : [],
      },
    })
    if (isUnmounted) return
    await refreshSchedules()
    if (isUnmounted) return
    showSchedModal.value = false
    toast('已加入定时加群计划（可在「任务与恢复」页面随时管理或试跑）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存定时加群计划失败', 'error')
  } finally {
    if (!isUnmounted) savingSched.value = false
  }
}

async function refreshAndSyncMaster() {
  if (syncLoading.value) return
  const masterId = syncMasterId.value
  const includeChannels = syncIncludeChannels.value
  if (!masterId) return toast('请先选择主号', 'error')
  syncLoading.value = true
  try {
    await api.refreshJoinedGroups(masterId)
    if (isUnmounted) return
    const res = await api.syncFromMaster(masterId, includeChannels)
    if (isUnmounted) return
    if (res.syncable_count === 0) {
      toast(`主号中未找到可同步的有效公开链接（缺少链接跳过 ${res.skipped_no_link} 个）`, 'info')
    } else {
      linksText.value = res.formatted
      markLinksMutated()
      syncExcludeMasterId.value = masterId
      const next = new Set(selectedIds.value)
      next.delete(masterId)
      selectedIds.value = next
      if (!taskName.value.trim()) {
        const m = store.accounts.find((a) => a.id === masterId)
        taskName.value = `同步主号 ${m?.phone || ''}`
      }
      toast(
        `已导入 ${res.syncable_count} 个可加入链接（缺少邀请链接跳过 ${res.skipped_no_link} 个），主号已排除`,
        'success',
      )
      showSyncModal.value = false
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '同步主号群组失败', 'error')
  } finally {
    syncLoading.value = false
  }
}

async function createJoinTask() {
  if (creating.value) return
  const ids = Array.from(selectedIds.value).filter((id) => id !== syncExcludeMasterId.value)
  if (ids.length === 0) return toast('请先选择加群账号', 'error')
  if (!linksText.value.trim()) return toast('请填写目标群组/频道链接', 'error')
  const checked = validateJoinIntervals()
  if (!checked.ok) return toast(checked.error, 'error')
  const safeConcurrency = Math.max(1, Math.min(5, Math.floor(Number(concurrency.value) || 1)))
  const safeDailyLimit = Math.max(0, Math.min(1000, Math.floor(Number(dailyLimitPerAccount.value) || 0)))
  creating.value = true
  try {
    const parsed = await api.parseLinks(linksText.value)
    if (isUnmounted) return
    linksText.value = parsed.formatted
    markLinksMutated()
    const giText =
      checked.groupIvMax && checked.groupIvMax > checked.groupIv
        ? `${checked.groupIv} ~ ${checked.groupIvMax} 秒随机`
        : `${checked.groupIv} 秒`
    const extraNotes: string[] = [`并发 ${safeConcurrency} 号`]
    if (safeDailyLimit > 0) extraNotes.push(`单号日上限 ${safeDailyLimit} 群`)
    if (shuffleTargets.value) extraNotes.push('每号随机乱序加群')
    if (autoMuteArchive.value) extraNotes.push('入群自动静音归档')
    const ok = await askConfirm({
      title: '确认创建批量加群任务',
      message: `${ids.length} 个账号 × ${parsed.count} 个链接（含 ${parsed.folder_count} 个共享文件夹）\n单群间隔 ${giText}，切换账号间隔 ${checked.accIv} 秒（${extraNotes.join(' · ')}）。\n加群成功后将自动刷新本地已加群缓存，方便直接勾选群发。\n\n停止任务不会退群或撤回已提交的入群申请。`,
      confirmText: '确认加群',
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const liveIds = ids.filter((id) => aliveIds.has(id))
    if (liveIds.length === 0) {
      toast('所选加群账号均已被移除，任务已取消', 'info')
      return
    }
    const task = await api.startJoinTask({
      name: taskName.value.trim() || undefined,
      account_ids: liveIds,
      text: parsed.formatted,
      group_interval: checked.groupIv,
      group_interval_max: checked.groupIvMax,
      account_interval: checked.accIv,
      concurrency: safeConcurrency,
      daily_limit_per_account: safeDailyLimit,
      shuffle_targets: shuffleTargets.value,
      auto_mute_archive: autoMuteArchive.value,
    })
    if (isUnmounted) return
    draftCtrl.runSilently(() => {
      taskName.value = ''
      removeSessionDraft(DRAFT_KEY)
    })
    toast('批量加群任务已创建并启动', 'success')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '创建批量加群任务失败', 'error')
  } finally {
    if (!isUnmounted) creating.value = false
  }
}

const joinTasks = computed(() => store.tasks.filter((t) => t.kind === 'join_groups'))

const taskActionBusy = ref(false)
async function stop(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.stopTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '停止任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function resume(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    await api.resumeTask(id)
    if (!isUnmounted) toast('任务已恢复执行（已处理项自动跳过）', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '恢复任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function cloneTask(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const t = await api.cloneTask(id)
    if (isUnmounted) return
    toast('已复用该任务参数并启动新任务', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '克隆任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function retryFailed(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const t = await api.retryFailedTask(id)
    if (isUnmounted) return
    toast('已启动仅重跑失败项任务', 'success')
    store.detailTaskId = t.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '重跑失败项失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
async function del(id: string) {
  if (taskActionBusy.value) return
  taskActionBusy.value = true
  try {
    const ok = await askConfirm({
      title: '删除加群任务',
      message: '删除此加群任务及进度记录？已加入的群组不受影响。',
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    await api.deleteTask(id)
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除任务失败', 'error')
  } finally {
    if (!isUnmounted) taskActionBusy.value = false
  }
}
</script>

<template>
  <div class="space-y-3.5">
    <!-- 顶部分段切换：批量加群 vs 批量拉人进群 -->
    <div class="card flex flex-wrap items-center justify-between gap-3 px-5 py-3.5">
      <div>
        <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">群组拓客中心 · 批量加群与精准拉人</h3>
        <p class="mt-0.5 text-xs text-[var(--muted)]">
          支持多号渐进式加群、链接验活与主号同步；或切换至「批量拉人进群」将采集线索分批拉入自有营销大群。
        </p>
      </div>
      <div class="segmented">
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'join' }"
          @click="activeTab = 'join'"
        >
          <Users class="mr-1 inline h-3.5 w-3.5" />
          批量加群
        </button>
        <button
          type="button"
          class="segmented-btn"
          :class="{ 'segmented-btn-active': activeTab === 'invite' }"
          @click="activeTab = 'invite'"
        >
          <UserPlus class="mr-1 inline h-3.5 w-3.5" />
          批量拉人进群
          <span v-if="inviteTasks.length > 0" class="badge badge-blue ml-1.5 tabular-nums">{{ inviteTasks.length }}</span>
        </button>
      </div>
    </div>

    <template v-if="activeTab === 'join'">
    <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
      <!-- Account Selection -->
      <div class="card flex flex-col p-5 xl:col-span-5">
        <div class="flex items-center justify-between gap-2">
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
            选择加群账号 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">（已选 {{ selectedIds.size }}）</span>
          </h3>
          <div class="flex gap-1.5">
            <button class="btn btn-xs" @click="selectAllAccounts">全选全部</button>
            <button class="btn btn-ghost btn-xs" @click="selectedIds = new Set()">清空</button>
          </div>
        </div>
        <div class="mt-2">
          <AccountTagQuickSelect
            v-model:search="joinAccountSearch"
            show-search
            :exclude-id="syncExcludeMasterId"
            @select-ids="(ids) => (selectedIds = new Set(ids))"
          />
        </div>
        <div
          v-if="syncExcludeMasterId"
          class="mt-2.5 flex items-center justify-between rounded-lg border border-[#c3d5fa] bg-[#edf3fe] px-3 py-1.5 text-xs text-[#1e56d9] dark:border-blue-500/30 dark:bg-blue-500/15 dark:text-blue-200"
        >
          <span>同步模式：已排除主号不参与加群</span>
          <button class="font-semibold underline" @click="syncExcludeMasterId = ''">退出同步</button>
        </div>
        <div class="mt-3 max-h-80 space-y-1.5 overflow-y-auto pr-1">
          <div v-if="store.accounts.length === 0" class="py-12 text-center text-xs text-[var(--muted)]">
            请先在「账号管理」导入账号
          </div>
          <div
            v-else-if="filteredJoinAccounts.length === 0"
            class="flex flex-col items-center gap-2 py-8 text-center text-xs text-[var(--muted)]"
          >
            <span>未找到匹配「{{ joinAccountSearch }}」的账号</span>
            <button type="button" class="btn btn-xs" @click="joinAccountSearch = ''">清空搜索</button>
          </div>
          <label
            v-for="a in filteredJoinAccounts"
            :key="a.id"
            class="flex cursor-pointer items-center justify-between rounded-[6px] px-3 py-2 text-xs transition-colors"
            :class="[
              a.id === syncExcludeMasterId ? 'cursor-not-allowed opacity-45' : '',
              selectedIds.has(a.id) ? 'bg-[var(--accent-soft)]' : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]',
            ]"
          >
            <div class="flex items-center gap-2">
              <input
                type="checkbox"
                :disabled="a.id === syncExcludeMasterId"
                :checked="selectedIds.has(a.id)"
                @change="toggleAccount(a.id)"
              />
              <span class="font-medium text-[var(--ink)]">{{ accountLabel(a) }}</span>
              <span v-if="a.is_master" class="badge badge-blue">主号</span>
            </div>
            <span class="badge" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
          </label>
        </div>
      </div>

      <!-- Target Links Form -->
      <div class="card space-y-3.5 p-5 xl:col-span-7">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">目标群组 / 频道 / 共享文件夹链接</h3>
          <div class="flex flex-wrap items-center gap-1.5">
            <input ref="joinLinksFileInput" type="file" accept=".txt,.csv,text/plain,text/csv" class="hidden" @change="onLoadLinksFile" />
            <button
              class="btn btn-sm"
              :class="showDiscoverPanel ? 'btn-primary' : ''"
              :disabled="healthyAccounts.length === 0"
              title="按行业关键词在 Telegram 全网搜索发现公开群组与频道，勾选后一键带入待加列表"
              @click="showDiscoverPanel = !showDiscoverPanel"
            >
              <Search class="h-3.5 w-3.5" />
              全网发现公开群
            </button>
            <button
              class="btn btn-sm"
              :disabled="prechecking || healthyAccounts.length === 0"
              title="使用单个健康账号无痕探测目标链接有效性、群人数、是否纯广播频道或需审批（单次上限 50 条）"
              @click="runPrecheckLinks"
            >
              <SearchCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
              {{ prechecking ? '验活中…' : '批量验活' }}
            </button>
            <div class="relative">
              <button
                type="button"
                class="btn btn-sm"
                @click.stop="showJoinToolsMenu = !showJoinToolsMenu"
              >
                <span>导入 / 整理</span>
                <ChevronDown class="h-3.5 w-3.5 opacity-65" />
              </button>
              <div v-if="showJoinToolsMenu" class="fixed inset-0 z-20" @click="showJoinToolsMenu = false"></div>
              <div
                v-if="showJoinToolsMenu"
                class="absolute right-0 z-30 mt-1.5 w-48 overflow-hidden rounded-[9px] border border-[var(--line)] bg-[var(--surface)] p-1 text-xs shadow-lg"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="showJoinToolsMenu = false; joinLinksFileInput?.click()"
                >
                  <Upload class="h-3.5 w-3.5 text-[var(--muted)]" />
                  <span>载入本地 TXT / CSV</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)]"
                  @click="showJoinToolsMenu = false; showSyncModal = true"
                >
                  <FolderSync class="h-3.5 w-3.5 text-[var(--accent)]" />
                  <span>从主号同步已加群组</span>
                </button>
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 py-1.5 text-left text-[var(--ink)] hover:bg-[var(--surface-alt)] disabled:opacity-45"
                  :disabled="organizing"
                  @click="showJoinToolsMenu = false; organizeLinks()"
                >
                  <Sparkles class="h-3.5 w-3.5 text-amber-500" />
                  <span>{{ organizing ? '整理去重中…' : '链接规范整理去重' }}</span>
                </button>
              </div>
            </div>
          </div>
        </div>
        <!-- Telegram 全网公开群组/频道关键词发现面板 -->
        <div
          v-if="showDiscoverPanel"
          class="space-y-2.5 rounded-[8px] border border-[var(--accent)]/25 bg-[var(--accent-soft)]/40 p-3.5 text-xs"
        >
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="font-semibold text-[var(--ink)]">Telegram 全网公开群组 / 频道关键词发现</span>
            <button type="button" class="btn btn-ghost btn-xs" @click="showDiscoverPanel = false">
              <X class="h-3.5 w-3.5" />
            </button>
          </div>
          <div class="flex flex-wrap items-center gap-2">
            <input
              v-model="discoverQuery"
              maxlength="64"
              class="input min-w-[200px] flex-1 !bg-[var(--surface)] !py-1.5 text-xs"
              placeholder="输入行业关键词（如：web3、crypto、跨境电商、usdt、amazon）…"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); runDiscoverPublicGroups() } }"
            />
            <label class="flex cursor-pointer items-center gap-1 text-[11px] text-[var(--ink-secondary)]">
              <input v-model="discoverSkipChannels" type="checkbox" />
              <span>仅看群聊</span>
            </label>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="discoverBusy || discoverQuery.trim().length < 2"
              @click="runDiscoverPublicGroups"
            >
              <Search class="h-3 w-3" />
              {{ discoverBusy ? '检索中…' : '全网搜索' }}
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="discoverBusy"
              title="填入任意公开频道 @username 裂变同类受众频道，或留空拉取探测号个性化推荐频道 (channels.getChannelRecommendations)"
              @click="runDiscoverSimilarChannels"
            >
              相似频道裂变
            </button>
          </div>
          <template v-if="filteredDiscoverItems.length > 0">
            <div class="max-h-52 space-y-1 overflow-y-auto pr-0.5">
              <label
                v-for="item in filteredDiscoverItems"
                :key="item.link"
                class="flex cursor-pointer items-center justify-between gap-2 rounded-[5px] border border-[var(--line-subtle)] bg-[var(--surface)] px-2.5 py-1.5 hover:bg-[var(--surface-hover)]"
              >
                <div class="flex min-w-0 items-center gap-2">
                  <input
                    type="checkbox"
                    :checked="discoverChecked.has(item.link)"
                    @change="toggleDiscoverLink(item.link)"
                  />
                  <div class="min-w-0">
                    <div class="flex flex-wrap items-center gap-1.5">
                      <span class="truncate font-medium text-[var(--ink)]">{{ item.title }}</span>
                      <span class="badge badge-gray !py-0 !text-[10px]">{{ item.entity_type }}</span>
                      <span v-if="item.is_forum" class="badge badge-blue !py-0 !text-[10px]">话题群</span>
                      <span v-if="item.already_joined" class="badge badge-green !py-0 !text-[10px]">探测号已加</span>
                    </div>
                    <div class="mono text-[11px] text-[var(--muted)]">@{{ item.username }}</div>
                  </div>
                </div>
                <span class="shrink-0 tabular-nums text-[11px] text-[var(--muted)]">
                  {{ item.participants_count != null ? `${item.participants_count.toLocaleString()} 人` : '-' }}
                </span>
              </label>
            </div>
            <div class="flex items-center justify-between gap-2 pt-0.5">
              <span class="text-[11px] text-[var(--muted)]">
                共发现 {{ filteredDiscoverItems.length }} 个 · 已勾选 {{ filteredDiscoverItems.filter((i) => discoverChecked.has(i.link)).length }} 个
              </span>
              <button type="button" class="btn btn-primary btn-xs" @click="appendDiscoveredLinksToInput">
                <UserPlus class="h-3 w-3" />
                带入下方待加列表
              </button>
            </div>
          </template>
        </div>

        <input v-model="taskName" class="input" placeholder="任务名称（可选，留空自动生成）" />
        <textarea
          v-model="linksText"
          rows="7"
          class="textarea mono text-xs leading-relaxed"
          placeholder="粘贴后可自动分行去重，支持空格、换行和逗号：&#10;@群组或频道用户名&#10;https://t.me/+邀请代码&#10;https://t.me/addlist/共享文件夹代码"
          @input="markLinksMutated"
        ></textarea>
        <div
          v-if="joinLinkCoverageAudit.alreadyCoveredCount > 0"
          class="flex flex-wrap items-center justify-between gap-2 rounded-[7px] border border-amber-300/75 bg-amber-50/75 px-3 py-2 text-xs text-amber-900 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-200"
        >
          <span>
            本地资产库防重提示：待加列表中有 <strong class="tabular-nums">{{ joinLinkCoverageAudit.alreadyCoveredCount }}</strong> 个公开群已有号池账号在群内<template v-if="joinLinkCoverageAudit.allSelectedJoinedCount > 0">（其中 <strong class="tabular-nums">{{ joinLinkCoverageAudit.allSelectedJoinedCount }}</strong> 个已被当前所选账号全部加入）</template>。
          </span>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              v-if="joinLinkCoverageAudit.allSelectedJoinedCount > 0"
              type="button"
              class="btn btn-xs"
              @click="pruneCoveredJoinLinks('all_selected_joined')"
            >
              剔除所选号全已加 ({{ joinLinkCoverageAudit.allSelectedJoinedCount }})
            </button>
            <button
              type="button"
              class="btn btn-xs"
              @click="pruneCoveredJoinLinks('any_covered')"
            >
              剔除号池已覆盖 ({{ joinLinkCoverageAudit.alreadyCoveredCount }})
            </button>
          </div>
        </div>
        <div class="space-y-3 pt-1">
          <div class="surface-muted grid grid-cols-2 gap-3 rounded-[8px] p-3 text-xs text-[var(--ink-secondary)] sm:grid-cols-4">
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">单群间隔（秒）</label>
              <div class="flex items-center gap-1">
                <input v-model.number="groupInterval" type="number" min="0" max="3600" class="input !bg-[var(--surface)] !py-1 tabular-nums text-xs" />
                <span>~</span>
                <input
                  v-model="groupIntervalMax"
                  type="number"
                  min="0"
                  max="3600"
                  class="input !bg-[var(--surface)] !py-1 tabular-nums text-xs"
                  placeholder="上限"
                  title="随机间隔上限（留空则固定）"
                />
              </div>
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">账号切换间隔（秒）</label>
              <input v-model.number="accountInterval" type="number" min="0" max="3600" class="input !bg-[var(--surface)] !py-1 tabular-nums text-xs" />
            </div>
            <div>
              <label class="mb-1 block text-[11px] font-medium text-[var(--muted)]">并发执行账号数</label>
              <AppSelect
                v-model="concurrency"
                :options="[
                  { value: 1, label: '1（串行）' },
                  { value: 2, label: '2 号并发' },
                  { value: 3, label: '3 号并发' },
                  { value: 4, label: '4 号并发' },
                  { value: 5, label: '5 号并发' },
                ]"
                size="xs"
                surface="card"
                tabular
              />
            </div>
            <div>
              <label
                class="mb-1 block text-[11px] font-medium text-[var(--muted)]"
                title="每个账号每日最多加入群组/频道上限（跨任务持久化），填 0 表示不限制"
              >
                单号日上限（0=不限）
              </label>
              <input
                v-model.number="dailyLimitPerAccount"
                type="number"
                min="0"
                max="1000"
                class="input !bg-[var(--surface)] !py-1 tabular-nums text-xs"
                placeholder="0"
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-3">
            <div class="flex flex-wrap items-center gap-3 text-xs text-[var(--ink-secondary)]">
              <label class="flex cursor-pointer items-center gap-1.5">
                <input v-model="shuffleTargets" type="checkbox" />
                <span>每号随机打乱加群顺序</span>
              </label>
              <label
                class="flex cursor-pointer items-center gap-1.5"
                title="加入群组/频道成功后自动执行静音通知并移入归档文件夹，避免大群刷屏污染收件箱"
              >
                <input v-model="autoMuteArchive" type="checkbox" />
                <span>入群后自动静音归档</span>
              </label>
              <span v-if="parseInfo" class="badge badge-blue tabular-nums">
                已解析 {{ parseInfo.count }} 个（文件夹 {{ parseInfo.folder_count }}）
              </span>
            </div>
            <div class="flex flex-wrap items-center gap-2">
              <button
                type="button"
                class="btn"
                title="将当前目标链接、每日限额与静音归档参数保存为每日自动定时加群计划"
                @click="openScheduleModal"
              >
                <CalendarClock class="h-3.5 w-3.5" />
                加入定时加群
              </button>
              <button class="btn btn-primary" :disabled="creating" @click="createJoinTask">
                {{ creating ? '创建中…' : '创建加群任务' }}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- Precheck Results Panel -->
    <div v-if="precheckResult" class="card overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-3">
        <div class="flex flex-wrap items-center gap-2">
          <SearchCheck class="h-4 w-4 text-emerald-600 dark:text-emerald-400" />
          <h3 class="text-[14px] font-semibold text-[var(--ink)]">链接预检验活结果</h3>
          <span class="badge badge-green tabular-nums">有效 {{ precheckResult.valid_count }}</span>
          <span v-if="precheckResult.invalid_count > 0" class="badge badge-red tabular-nums">
            失效/付费 {{ precheckResult.invalid_count }}
          </span>
          <span v-if="precheckResult.channel_count > 0" class="badge badge-amber tabular-nums">
            广播频道 {{ precheckResult.channel_count }}
          </span>
          <span v-if="precheckResult.approval_count > 0" class="badge badge-gray tabular-nums">
            需审批 {{ precheckResult.approval_count }}
          </span>
          <span class="text-[11px] text-[var(--muted)]">探测号：{{ precheckResult.account_label }}</span>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <AppSelect
            v-model="precheckProbeAccountId"
            :options="healthyAccounts.map((a) => ({ value: a.id, label: accountLabel(a) }))"
            placeholder="选择探测账号…"
            empty-text="暂无健康账号"
            size="xs"
            fit
            title="切换探测账号"
          />
          <button
            v-if="precheckResult.invalid_count > 0"
            type="button"
            class="btn btn-xs"
            @click="filterPrecheckedLinks({})"
          >
            <Trash2 class="h-3 w-3" />
            剔除失效链接
          </button>
          <button
            v-if="precheckResult.invalid_count > 0 || precheckResult.channel_count > 0"
            type="button"
            class="btn btn-xs"
            @click="filterPrecheckedLinks({ dropChannels: true })"
          >
            <Trash2 class="h-3 w-3" />
            剔除失效与频道
          </button>
          <button
            v-if="precheckResult.approval_count > 0"
            type="button"
            class="btn btn-xs"
            @click="filterPrecheckedLinks({ dropChannels: true, dropApproval: true })"
          >
            仅留免审群组
          </button>
          <button type="button" class="btn btn-ghost btn-xs" @click="precheckResult = null">
            收起
          </button>
        </div>
      </div>
      <div class="table-wrap max-h-72 overflow-y-auto">
        <table class="data-table">
          <thead>
            <tr>
              <th>目标链接</th>
              <th>状态</th>
              <th>类型</th>
              <th>群组/频道名称</th>
              <th>人数/规模</th>
              <th>说明</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="it in precheckResult.items" :key="it.link">
              <td class="mono max-w-[220px] truncate text-xs text-[var(--ink-secondary)]" :title="it.link">
                {{ it.label || it.link }}
              </td>
              <td>
                <span class="badge" :class="precheckStatusBadge(it.status)">
                  {{ precheckStatusText(it.status) }}
                </span>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                <span>{{ it.entity_type }}</span>
                <span v-if="it.is_forum" class="badge badge-blue ml-1 !text-[10px]">话题群</span>
              </td>
              <td class="max-w-[200px] truncate text-xs font-medium text-[var(--ink)]" :title="it.title">
                {{ it.title || '-' }}
              </td>
              <td class="tabular-nums text-xs text-[var(--ink-secondary)]">
                {{ it.participants_count !== null ? it.participants_count.toLocaleString() : '-' }}
              </td>
              <td class="text-xs text-[var(--muted)]">{{ it.note }}</td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>

    <!-- Join Tasks List -->
    <div class="card overflow-hidden">
      <div class="border-b border-[var(--line-subtle)] px-5 py-3.5">
        <h3 class="text-[14px] font-semibold text-[var(--ink)]">
          加群任务队列 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ joinTasks.length }})</span>
        </h3>
      </div>
      <div class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>任务名称</th>
              <th>状态</th>
              <th>进度</th>
              <th>倒计时 / 摘要</th>
              <th>创建时间</th>
              <th class="w-52 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="joinTasks.length === 0">
              <td colspan="6" class="py-10 text-center text-xs text-[var(--muted)]">暂无加群任务</td>
            </tr>
            <tr v-for="t in joinTasks" :key="t.id">
              <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
              <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
              <td class="tabular-nums text-xs text-[var(--ink-secondary)]">
                {{ t.processed }} / {{ t.total }}（成功 {{ t.succeeded }} · 跳过/待审 {{ t.skipped }} · 失败 {{ t.failed }}）
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ t.created_at }}</td>
              <td class="text-right">
                <div class="inline-flex flex-wrap justify-end gap-1.5">
                  <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                  <button class="btn btn-xs" :disabled="taskActionBusy" title="一键复用参数重新加群" @click="cloneTask(t.id)">
                    <Copy class="h-3 w-3" />
                    克隆
                  </button>
                  <button
                    v-if="canRetryFailedTask(t)"
                    class="btn btn-xs"
                    :disabled="taskActionBusy"
                    title="仅重跑明确失败的加群目标"
                    @click="retryFailed(t.id)"
                  >
                    <RotateCcw class="h-3 w-3" />
                    重跑失败
                  </button>
                  <button v-if="isTaskRunning(t.status)" class="btn btn-danger btn-xs" :disabled="taskActionBusy" @click="stop(t.id)">停止</button>
                  <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="taskActionBusy" @click="resume(t.id)">恢复</button>
                  <button v-if="!isTaskRunning(t.status)" class="btn btn-ghost btn-xs" :disabled="taskActionBusy" @click="del(t.id)">删除</button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </div>
    </template>

    <!-- Tab 2: 批量拉人进群 (InviteGroup) -->
    <template v-else>
      <div class="flex flex-wrap items-center justify-between gap-2 rounded-[10px] border border-[var(--accent)]/25 bg-[var(--accent-soft)] px-4 py-2.5 text-xs">
        <span class="text-[var(--ink-secondary)]">
          已上线独立「<strong class="text-[var(--ink)]">筛号与拉群</strong>」工作台：支持 <strong class="text-[var(--ink)]">批量手机号转 TG UID</strong>、以及 <strong class="text-[var(--ink)]">+手机号 / TG UID / 多群轮询 / 隐私降级私信</strong> 升级版拉群。
        </span>
        <a
          href="#/phone_invite"
          class="btn btn-primary btn-xs shrink-0"
          @click="store.phoneInviteOpenTab = 'invite'"
        >
          打开升级版筛号与拉群 →
        </a>
      </div>
      <div class="grid grid-cols-1 gap-3.5 xl:grid-cols-12">
        <!-- 左 5 列：拉人号池 -->
        <div class="card flex flex-col p-5 xl:col-span-5">
          <div class="flex items-center justify-between gap-2">
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">
              拉人账号轮询池 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">（已选 {{ inviteSelectedIds.size }}）</span>
            </h3>
            <div class="flex gap-1.5">
              <button class="btn btn-xs" @click="selectAllInviteHealthyAccounts">全选健康号</button>
              <button class="btn btn-ghost btn-xs" @click="inviteSelectedIds = new Set()">清空</button>
            </div>
          </div>
          <p class="mt-1 text-[11.5px] text-[var(--muted)]">
            勾选的账号需已加入目标群组且群开启「允许成员拉人」或具备管理员权限；单号触发限流/日上限自动切换下一号。
          </p>
          <div class="mt-2">
            <AccountTagQuickSelect
              v-model:search="inviteAccountSearch"
              show-search
              @select-ids="(ids) => (inviteSelectedIds = new Set(ids))"
            />
          </div>
          <div class="mt-3 max-h-80 space-y-1.5 overflow-y-auto pr-1">
            <div v-if="store.accounts.length === 0" class="py-10 text-center text-xs text-[var(--muted)]">
              请先在「账号管理」导入账号
            </div>
            <div
              v-else-if="filteredInviteAccounts.length === 0"
              class="flex flex-col items-center gap-2 py-8 text-center text-xs text-[var(--muted)]"
            >
              <span>未找到匹配「{{ inviteAccountSearch }}」的账号</span>
              <button type="button" class="btn btn-xs" @click="inviteAccountSearch = ''">清空搜索</button>
            </div>
            <label
              v-for="a in filteredInviteAccounts"
              :key="a.id"
              class="flex cursor-pointer items-center justify-between rounded-[6px] px-3 py-2 text-xs transition-colors"
              :class="
                inviteSelectedIds.has(a.id)
                  ? 'bg-[var(--accent-soft)]'
                  : 'bg-[var(--surface-alt)] hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex items-center gap-2">
                <input type="checkbox" :checked="inviteSelectedIds.has(a.id)" @change="toggleInviteAccount(a.id)" />
                <span class="font-medium text-[var(--ink)]">{{ accountLabel(a) }}</span>
              </div>
              <span class="badge" :class="statusBadgeClass(a.status)">{{ a.status }}</span>
            </label>
          </div>
        </div>

        <!-- 右 7 列：目标群与待拉名单 -->
        <div class="card space-y-3.5 p-5 xl:col-span-7">
          <div>
            <h3 class="text-[14.5px] font-semibold text-[var(--ink)]">目标群组与待邀请名单</h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              支持从「线索采集 / CRM 线索池」一键带入 @用户名名单；隐私受限或已在群用户自动记录跳过，受全局每日拉人配额护栏保护。
            </p>
          </div>
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <div class="mb-1 flex flex-wrap items-center justify-between gap-1.5">
                <label class="text-xs font-medium text-[var(--ink-secondary)]">目标群组（@群用户名 / t.me 链接 / 群 ID）</label>
                <AppSelect
                  v-if="dirInviteGroups.length > 0"
                  :model-value="inviteGroupQuickPick"
                  :options="inviteGroupQuickOptions"
                  size="xs"
                  fit
                  @update:model-value="pickInviteGroupFromDirectory(String($event || ''))"
                />
              </div>
              <input v-model="inviteGroupLink" class="input mono text-xs" placeholder="例如：@my_vip_group 或 https://t.me/my_vip_group" />
              <div
                v-if="matchedInviteDirGroup"
                class="mt-1.5 flex flex-wrap items-center justify-between gap-2 rounded-[6px] border px-2.5 py-1.5 text-[11px]"
                :class="
                  selectedInviteNotInGroupCount > 0
                    ? 'border-amber-500/35 bg-amber-500/10 text-amber-800 dark:text-amber-200'
                    : 'border-emerald-500/30 bg-emerald-500/8 text-emerald-800 dark:text-emerald-200'
                "
              >
                <span>
                  匹配资产库「{{ matchedInviteDirGroup.title }}」· 群内健康号 <strong class="tabular-nums">{{ matchedInviteHealthyMemberIds.length }}</strong> 个
                  <template v-if="selectedInviteNotInGroupCount > 0">
                    （当前已选中有 <strong class="tabular-nums">{{ selectedInviteNotInGroupCount }}</strong> 个未在该群缓存中）
                  </template>
                </span>
                <button
                  v-if="matchedInviteHealthyMemberIds.length > 0"
                  type="button"
                  class="cursor-pointer font-semibold underline hover:opacity-80"
                  @click="selectOnlyJoinedInviteAccounts"
                >
                  仅选已进群健康号 ({{ matchedInviteHealthyMemberIds.length }})
                </button>
              </div>
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">任务名称（选填）</label>
              <input v-model="inviteTaskName" class="input text-xs" placeholder="留空自动生成" />
            </div>
          </div>
          <div>
            <div class="mb-1 flex flex-wrap items-center justify-between gap-2">
              <label class="text-xs font-medium text-[var(--ink-secondary)]">
                待拉人名单（每行一个 @username 或 t.me/username）
              </label>
              <div class="flex flex-wrap items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :class="showCrmPullBar ? '!border-[var(--accent)] !text-[var(--accent)]' : ''"
                  title="按意向评分、跟进阶段或标签一键从 CRM 线索池提取有 @用户名的客户"
                  @click="showCrmPullBar = !showCrmPullBar"
                >
                  <Database class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
                  从 CRM 提取
                </button>
                <label class="btn btn-xs cursor-pointer" title="从本地 TXT 或 CSV 文件载入待拉人用户名名单">
                  <Upload class="h-3 w-3" />
                  载入 TXT/CSV
                  <input type="file" accept=".txt,.csv,text/plain,text/csv" class="hidden" @change="onLoadInviteFile" />
                </label>
                <span class="badge badge-blue tabular-nums">已识别 {{ parsedInviteTargets.length }} 个 @用户名</span>
                <span
                  v-if="duplicateInviteTokensCount > 0"
                  class="badge badge-gray tabular-nums"
                >
                  重复 {{ duplicateInviteTokensCount }}
                </span>
                <span
                  v-if="skippedInviteTokensCount > 0"
                  class="badge badge-amber tabular-nums"
                  title="批量拉人仅支持有效 @username 或 t.me/username（纯数字 ID / 表头 / 邀请链接会自动忽略）"
                >
                  忽略 {{ skippedInviteTokensCount }} 项无效
                </span>
                <button
                  v-if="skippedInviteTokensCount > 0 || duplicateInviteTokensCount > 0"
                  type="button"
                  class="btn btn-xs text-[var(--accent)]"
                  @click="cleanInviteTargetsText"
                >
                  一键清洗去重
                </button>
              </div>
            </div>

            <div
              v-if="showCrmPullBar"
              class="mb-2 flex flex-wrap items-center gap-2 rounded-[7px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5 text-xs"
            >
              <span class="font-medium text-[var(--ink-secondary)]">CRM 提取条件：</span>
              <AppSelect
                v-model="crmPullMinScore"
                :options="[
                  { value: 0, label: '不限意向分' },
                  { value: 45, label: '中意向及以上 (≥45分)' },
                  { value: 70, label: '高意向优先 (≥70分)' },
                ]"
                size="xs"
                fit
              />
              <AppSelect
                v-model="crmPullStatus"
                :options="[
                  { value: 'all', label: '全部有效阶段' },
                  { value: 'replied', label: '仅已回复' },
                  { value: 'contacted', label: '仅已触达' },
                  { value: 'new', label: '仅未触达新线索' },
                  { value: 'converted', label: '仅已转化客户' },
                ]"
                size="xs"
                fit
              />
              <input
                v-model="crmPullTag"
                maxlength="40"
                class="input !h-7 !w-32 !bg-[var(--surface)] text-xs"
                placeholder="标签过滤(选填)"
                @keydown.enter.prevent="pullInviteTargetsFromCrm"
              />
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="pullingCrmLeads"
                @click="pullInviteTargetsFromCrm"
              >
                {{ pullingCrmLeads ? '提取中…' : '提取并去重填入' }}
              </button>
            </div>
            <textarea
              v-model="inviteTargetsText"
              rows="6"
              class="textarea mono text-xs"
              placeholder="@alice_crypto&#10;@bob_trader&#10;https://t.me/charlie_dev"
            ></textarea>
          </div>
          <div
            v-if="invitePoolEstimate.targetCount > 0 || invitePoolEstimate.standbyDepleted"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[7px] border px-3 py-2 text-[11.5px]"
            :class="
              invitePoolEstimate.healthySenders === 0 || invitePoolEstimate.standbyDepleted
                ? 'border-rose-500/35 bg-rose-500/10 text-rose-800 dark:text-rose-200'
                : invitePoolEstimate.overCap
                  ? 'border-amber-500/35 bg-amber-500/10 text-amber-800 dark:text-amber-200'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--ink-secondary)]'
            "
          >
            <span class="tabular-nums">
              号池预估：可用拉人号 <strong>{{ invitePoolEstimate.healthySenders }}</strong> 个<template v-if="invitePoolEstimate.restrictedSenders > 0">（含受限 {{ invitePoolEstimate.restrictedSenders }}）</template>
              <template v-if="invitePoolEstimate.targetCount > 0">
                · 预计耗时约 <strong>{{ invitePoolEstimate.estDuration }}</strong>
                <template v-if="invitePoolEstimate.dailyCap > 0">
                  · 今日总配额 <strong>{{ invitePoolEstimate.dailyCap }}</strong> 人<template v-if="invitePoolEstimate.overCap">（低于待拉名单 {{ invitePoolEstimate.targetCount }} 人，建议加号或配热备池）</template>
                </template>
              </template>
            </span>
            <span
              v-if="invitePoolEstimate.standbyTag"
              class="font-medium tabular-nums"
              :class="invitePoolEstimate.standbyDepleted ? 'text-rose-600 dark:text-rose-300' : 'text-emerald-700 dark:text-emerald-300'"
            >
              {{
                invitePoolEstimate.standbyDepleted
                  ? `热备池 #${invitePoolEstimate.standbyTag} 已枯竭（0 可替补健康号）`
                  : `热备池 #${invitePoolEstimate.standbyTag} 余 ${invitePoolEstimate.standbyHealthy} 号`
              }}
            </span>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-3 border-t border-[var(--line-subtle)] pt-3 text-xs">
            <div class="flex flex-wrap items-center gap-3 text-[var(--ink-secondary)]">
              <label class="flex items-center gap-1.5">
                单人间隔
                <input v-model.number="inviteInterval" type="number" min="2" max="3600" class="input tabular-nums !w-16" />
                <span>~</span>
                <input v-model="inviteIntervalMax" type="number" min="0" max="3600" class="input tabular-nums !w-16" placeholder="上限" />
                秒
              </label>
              <label class="flex items-center gap-1.5" title="与系统设置中的「全局单号日拉人上限」取较严值；0=仅遵循全局护栏">
                单号日上限
                <input v-model.number="inviteDailyLimit" type="number" min="0" max="500" class="input tabular-nums !w-16" />
                人
              </label>
              <AppSelect
                v-if="inviteStandbyTagOptions.length > 1"
                v-model="inviteStandbyTag"
                :options="inviteStandbyTagOptions"
                size="xs"
                fit
                :menu-min-width="170"
                title="当拉人操作号触发 PEER_FLOOD / 掉线退役时，自动从指定热备标签池拉起健康号顶替入池"
              />
            </div>
            <button
              type="button"
              class="btn btn-primary"
              :disabled="creatingInvite || inviteSelectedIds.size === 0 || parsedInviteTargets.length === 0"
              @click="createInviteTask"
            >
              <UserPlus class="h-3.5 w-3.5" />
              {{ creatingInvite ? '创建中…' : `启动批量拉人 (${parsedInviteTargets.length} 人)` }}
            </button>
          </div>
        </div>
      </div>

      <!-- 拉人任务队列 -->
      <div class="card overflow-hidden">
        <div class="border-b border-[var(--line-subtle)] px-5 py-3.5">
          <h3 class="text-[14px] font-semibold text-[var(--ink)]">
            拉人进群任务列表 <span class="tabular-nums text-xs font-normal text-[var(--muted)]">({{ inviteTasks.length }})</span>
          </h3>
        </div>
        <div class="table-wrap">
          <table class="data-table">
            <thead>
              <tr>
                <th>任务名称</th>
                <th>状态</th>
                <th>进度（成功 / 跳过 / 失败）</th>
                <th>倒计时 / 摘要</th>
                <th>创建时间</th>
                <th class="w-48 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="inviteTasks.length === 0">
                <td colspan="6" class="py-8 text-center text-xs text-[var(--muted)]">暂无批量拉人任务</td>
              </tr>
              <tr v-for="t in inviteTasks" :key="t.id">
                <td class="font-medium text-[var(--ink)]">{{ t.name }}</td>
                <td><span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span></td>
                <td class="tabular-nums text-xs">
                  <span class="font-semibold text-emerald-700 dark:text-emerald-400">{{ t.succeeded }}</span> /
                  <span class="text-amber-700 dark:text-amber-400">{{ t.skipped }}</span> /
                  <span class="font-semibold text-rose-600 dark:text-rose-400">{{ t.failed }}</span>
                  <span class="text-[var(--muted)]">（共 {{ t.total }}）</span>
                </td>
                <td class="text-xs text-[var(--muted)]">
                  {{ t.summary }}
                  <span v-if="t.countdown" class="ml-1 font-medium text-[var(--accent)]">· {{ t.countdown }}</span>
                </td>
                <td class="tabular-nums text-xs text-[var(--muted)]">{{ t.created_at }}</td>
                <td class="text-right">
                  <div class="inline-flex flex-wrap justify-end gap-1.5">
                    <button class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
                    <button class="btn btn-xs" :disabled="taskActionBusy" title="一键复用参数重新拉人" @click="cloneTask(t.id)">
                      <Copy class="h-3 w-3" />
                      克隆
                    </button>
                    <button
                      v-if="canRetryFailedTask(t)"
                      class="btn btn-xs"
                      :disabled="taskActionBusy"
                      title="仅重跑明确失败的拉人目标"
                      @click="retryFailed(t.id)"
                    >
                      <RotateCcw class="h-3 w-3" />
                      重跑失败
                    </button>
                    <button v-if="isTaskRunning(t.status)" class="btn btn-danger btn-xs" :disabled="taskActionBusy" @click="stop(t.id)">停止</button>
                    <button v-else-if="canResumeTask(t)" class="btn btn-primary btn-xs" :disabled="taskActionBusy" @click="resume(t.id)">恢复</button>
                    <button v-if="!isTaskRunning(t.status)" class="btn btn-ghost btn-xs" :disabled="taskActionBusy" @click="del(t.id)">删除</button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </template>

    <!-- Schedule Join Groups Modal -->
    <div v-if="showSchedModal" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!savingSched && (showSchedModal = false)">
      <div class="modal-panel w-full max-w-lg p-6">
        <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">保存为定时加群计划</h3>
        <p class="mt-1 text-xs text-[var(--muted)]">
          配合「单号日上限（如 5–10 群）+ 随机打乱 + 每日随机抖动」，可让新号库每天温和渐进扩群，大幅降低批量入群风控。
        </p>
        <div class="mt-4 space-y-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">计划名称</label>
            <input v-model="schedName" class="input" placeholder="例如：新号每日渐进加群" />
          </div>
          <div class="grid grid-cols-2 gap-3">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">调度周期</label>
              <AppSelect
                v-model="schedKind"
                :options="[
                  { value: 'daily', label: '每日循环执行' },
                  { value: 'once', label: '单次定时执行' },
                ]"
              />
            </div>
            <div v-if="schedKind === 'daily'">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">每日触发时间</label>
              <input v-model="schedDailyTime" type="time" class="input tabular-nums" />
            </div>
            <div v-else>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">单次执行时间</label>
              <input v-model="schedRunAt" type="datetime-local" class="input tabular-nums" />
            </div>
          </div>
          <div v-if="schedKind === 'daily'" class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">随机抖动（±分钟，防整点特征）</label>
              <input v-model.number="schedJitter" type="number" min="0" max="180" class="input tabular-nums" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">执行星期（不选为每天）</label>
              <div class="flex flex-wrap gap-1 pt-1">
                <button
                  v-for="(lbl, idx) in ['一', '二', '三', '四', '五', '六', '日']"
                  :key="idx"
                  type="button"
                  class="rounded px-2 py-1 text-[11px] font-medium transition-colors"
                  :class="
                    schedWeekdays.includes(idx + 1)
                      ? 'bg-[var(--accent)] text-[var(--accent-ink)]'
                      : 'bg-[var(--surface-alt)] text-[var(--ink-secondary)] hover:bg-[var(--surface-hover)]'
                  "
                  @click="toggleSchedWeekday(idx + 1)"
                >
                  周{{ lbl }}
                </button>
              </div>
            </div>
          </div>
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">
              动态账号标签（可选，逗号分隔；留空则使用当前勾选的 {{ selectedIds.size }} 个账号）
            </label>
            <input
              v-model="schedAccountTags"
              class="input text-xs"
              placeholder="例如：新号, 推广组A（每次触发时自动拉取命中标签的健康号）"
            />
            <div v-if="availableTags.length > 0" class="mt-1.5 flex flex-wrap gap-1">
              <button
                v-for="tag in availableTags"
                :key="tag"
                type="button"
                class="rounded bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
                @click="toggleSchedTagChip(tag)"
              >
                + {{ tag }}
              </button>
            </div>
          </div>
          <div class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-[11px] text-[var(--ink-secondary)]">
            将继承当前页面的目标链接、间隔（{{ groupInterval }}s）、单号日上限（{{
              dailyLimitPerAccount > 0 ? `${dailyLimitPerAccount} 群` : '不限'
            }}）、{{ shuffleTargets ? '随机乱序' : '按序' }}与{{
              autoMuteArchive ? '入群静音归档' : '常规通知'
            }}设置。
          </div>
        </div>
        <div class="mt-5 flex justify-end gap-2">
          <button type="button" class="btn" :disabled="savingSched" @click="showSchedModal = false">取消</button>
          <button type="button" class="btn btn-primary" :disabled="savingSched" @click="saveJoinSchedule">
            {{ savingSched ? '保存中…' : '保存定时加群计划' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Sync Master Modal -->
    <div v-if="showSyncModal" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!syncLoading && (showSyncModal = false)">
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">从主号同步群组</h3>
        <p class="mt-1 text-xs text-[var(--muted)]">
          读取主号已加入的公开群组/频道链接并填入目标框；主号本身自动排除不参与加群。
        </p>
        <div class="mt-4 space-y-3">
          <div>
            <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">选择主号</label>
            <AppSelect
              v-model="syncMasterId"
              :disabled="syncLoading"
              :options="store.accounts.map((a) => ({ value: a.id, label: `${accountLabel(a)}${a.is_master ? ' (主号)' : ''}` }))"
              placeholder="请选择主号…"
              empty-text="暂无可用账号"
            />
          </div>
          <label class="flex cursor-pointer items-center gap-2 text-xs text-[var(--ink-secondary)]">
            <input type="checkbox" v-model="syncIncludeChannels" :disabled="syncLoading" />
            同时同步主号已加入的频道
          </label>
        </div>
        <div class="mt-6 flex justify-end gap-2">
          <button class="btn" :disabled="syncLoading" @click="showSyncModal = false">取消</button>
          <button class="btn btn-primary" :disabled="syncLoading || !syncMasterId" @click="refreshAndSyncMaster">
            {{ syncLoading ? '读取主号群组中…' : '读取并导入链接' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
