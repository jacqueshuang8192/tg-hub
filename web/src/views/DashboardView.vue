<script setup lang="ts">
/**
 * Asp 运营驾驶舱视图（高信噪比三段式布局）。
 *
 * 1. 顶部精简状态与全局周期控制栏 + 告警条（仅异常时出现）；
 * 2. 统一视觉权重的 4 枚核心 KPI 指标卡（账号矩阵 / 任务调度 / 转化与触达 / 资产与风控）；
 * 3. 主工作区：趋势柱图（左）+ 实时任务与高频快捷入口（右）；
 * 4. 深度分析分页签工作台（账号与风控 / 转化与 ROI / 活跃与养号 / 客服与自动回复）。
 */
import { computed, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  Activity,
  AlertTriangle,
  ArrowUpRight,
  Bell,
  Bot,
  Crosshair,
  Download,
  FileText,
  Flame,
  FolderKanban,
  Globe,
  Inbox,
  Phone,
  Radio,
  Repeat,
  Send,
  ShieldAlert,
  ShieldCheck,
  Shuffle,
  UserCheck,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import {
  api,
  computeAccountHealthScore,
  computeActiveProxyDensity,
  downloadAuthenticatedFile,
  isAccountUnavailable,
  resolveAccountProxyEndpointKey,
  statusBadgeClass,
  taskKindName,
  type RiskAttributionReport,
  type SystemDiagnosticsReport,
} from '../api/client'
import { useEscapeKey } from '../composables/useEscapeKey'
import {
  askConfirm,
  refreshAll,
  refreshDashboard,
  store,
  toast,
  type AccountsPresetFilter,
  type LeadsPresetFilter,
} from '../stores/app'
import DashboardAnalyticsDeck, {
  type AnalyticsTabKey,
} from '../components/dashboard/DashboardAnalyticsDeck.vue'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const switchingDays = ref(false)
const rebalancingProxies = ref(false)
const showOverloadDetails = ref(false)
const activeAnalyticsTab = ref<AnalyticsTabKey>('risk')

// 全站多维一键运维健康体检弹窗
const diagModalOpen = ref(false)
const diagLoading = ref(false)
const diagReport = ref<SystemDiagnosticsReport | null>(null)
let diagSeq = 0

// 经营复盘报告与毒代理/号段风控溯源弹窗
const riskModalOpen = ref(false)
const riskLoading = ref(false)
const riskExporting = ref(false)
const riskDays = ref<number>(7)
const riskReport = ref<RiskAttributionReport | null>(null)
let riskSeq = 0
let isUnmounted = false

function closeDiagnosticsModal() {
  diagSeq += 1
  diagLoading.value = false
  diagModalOpen.value = false
}

function closeRiskModal() {
  riskSeq += 1
  riskLoading.value = false
  riskModalOpen.value = false
}

async function openRiskReportModal(days?: number) {
  if (days) riskDays.value = days
  const seq = ++riskSeq
  riskModalOpen.value = true
  riskLoading.value = true
  try {
    const res = await api.getSystemRiskReport(riskDays.value)
    if (isUnmounted || seq !== riskSeq) return
    riskReport.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === riskSeq) {
      toast(e?.message || '加载风控溯源与经营报告失败', 'error')
    }
  } finally {
    if (seq === riskSeq) riskLoading.value = false
  }
}

async function exportExecutiveReport(format: 'md' | 'csv') {
  if (riskExporting.value) return
  riskExporting.value = true
  try {
    const today = new Date().toISOString().slice(0, 10)
    await downloadAuthenticatedFile(
      api.exportExecutiveReportUrl(riskDays.value, format),
      `tg-ops-report-${riskDays.value}d-${today}.${format}`,
    )
    if (!isUnmounted) {
      toast(`已导出近 ${riskDays.value} 天经营复盘报告 (${format.toUpperCase()})`, 'success')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '导出经营复盘报告失败', 'error')
  } finally {
    if (!isUnmounted) riskExporting.value = false
  }
}

useEscapeKey(
  () => diagModalOpen.value || riskModalOpen.value,
  () => {
    if (riskModalOpen.value) closeRiskModal()
    else if (diagModalOpen.value) closeDiagnosticsModal()
  },
)

onMounted(() => {
  if (store.dashboardOpenRiskReport) {
    store.dashboardOpenRiskReport = false
    void openRiskReportModal(7)
  }
})

watch(
  () => store.dashboardOpenRiskReport,
  (val) => {
    if (val) {
      store.dashboardOpenRiskReport = false
      void openRiskReportModal(7)
    }
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
  diagSeq += 1
  riskSeq += 1
})

async function openDiagnosticsModal() {
  const seq = ++diagSeq
  diagModalOpen.value = true
  diagLoading.value = true
  try {
    const res = await api.getSystemDiagnostics()
    if (isUnmounted || seq !== diagSeq) return
    diagReport.value = res
  } catch (e: any) {
    if (!isUnmounted && seq === diagSeq) {
      toast(e?.message || '运行系统体检失败', 'error')
    }
  } finally {
    if (seq === diagSeq) diagLoading.value = false
  }
}

function jumpFromDiagnostic(
  tab: string,
  checkKey?: string,
  checkLevel?: string,
  actionLabel?: string,
) {
  closeDiagnosticsModal()
  if (!tab) return
  if (checkKey === 'live_ops_radar') {
    if (tab === 'channel_relay') store.relayOpenSourceHealth = true
    else if (tab === 'bots') store.botsPresetAction = { openChatInbox: true, chatInboxAllUnread: true }
    else if (tab === 'auto_reply') store.autoReplyOpenUnmatched = true
    else if (tab === 'leads') store.leadsPresetFilter = { tab: 'pool', status: 'replied' }
    else if (tab === 'accounts') {
      if (actionLabel?.includes('热备')) {
        store.accountsPresetFilter = { status: 'valid', sortBy: 'health_desc' }
      } else {
        store.accountsPresetFilter = { status: 'quota_exhausted' }
      }
    }
  } else if (checkKey === 'proxy_density' && tab === 'accounts') {
    store.accountsPresetFilter = { openProxyPool: true }
  } else if (checkKey === 'tasks_schedules' && tab === 'tasks') {
    store.tasksOpenSection = 'schedules'
    const hasCircuitBroken = store.schedules.some(
      (j) =>
        !j.enabled &&
        ((j.last_status || '').includes('自动熔断暂停') || (j.consecutive_failures || 0) >= 3),
    )
    if (hasCircuitBroken) {
      store.tasksSchedStatus = 'circuit_broken'
    }
  } else if (checkKey === 'account_roles_health' && tab === 'roles') {
    if (checkLevel === 'error') {
      store.rolesPresetStatus = 'degraded'
    } else if (pendingRoleDrafts.value > 0) {
      store.rolesOpenDrafts = true
    } else if (checkLevel === 'warn') {
      store.rolesPresetStatus = 'degraded'
    }
  }
  emit('navigate', tab)
}

function drillProxyBatchFromRiskReport(groupLabel: string) {
  closeRiskModal()
  if (groupLabel.includes('直连')) {
    drillAccounts({ sortBy: 'health_asc' })
    return
  }
  if (groupLabel.includes('全局代理')) {
    drillAccounts({ proxyHost: ' (全局)', sortBy: 'health_asc' })
    return
  }
  const cleanSearch = groupLabel.includes('未备注') ? '' : groupLabel
  drillAccounts({ openProxyPool: true, proxyPoolSearch: cleanSearch })
}

function drillTagFromRiskReport(tag: string) {
  closeRiskModal()
  const isUntagged = tag === '未打标签' || tag === '未分组' || !tag.trim()
  drillAccounts({
    tag: isUntagged ? '__untagged__' : tag,
    sortBy: 'health_asc',
  })
}

function jumpFromRiskReportBacklog(
  kind:
    | 'bot_unread'
    | 'role_drafts'
    | 'unmatched'
    | 'broken_relay'
    | 'quota_exhausted'
    | 'cooling_hot_leads'
    | 'write_blocked_groups'
    | 'depleted_standby'
    | 'role_gaps'
    | 'proxy_patrol'
    | 'omni_backlog',
) {
  closeRiskModal()
  if (kind === 'omni_backlog') {
    const hasErr = (riskReport.value?.channel_summary?.omni_inboxes_error || 0) > 0
    store.omniPresetFilter = hasErr
      ? { subTab: 'channels' }
      : { subTab: 'inbox', status: 'open', scope: 'unassigned' }
    emit('navigate', 'omnichannel')
  } else if (kind === 'bot_unread') {
    store.botsPresetAction = { openChatInbox: true, chatInboxAllUnread: true }
    emit('navigate', 'bots')
  } else if (kind === 'role_drafts') {
    store.rolesOpenDrafts = true
    emit('navigate', 'roles')
  } else if (kind === 'unmatched') {
    store.autoReplyOpenUnmatched = true
    emit('navigate', 'auto_reply')
  } else if (kind === 'broken_relay') {
    store.relayOpenSourceHealth = true
    emit('navigate', 'channel_relay')
  } else if (kind === 'quota_exhausted') {
    store.accountsPresetFilter = { status: 'quota_exhausted' }
    emit('navigate', 'accounts')
  } else if (kind === 'cooling_hot_leads') {
    store.leadsPresetFilter = { tab: 'pool' }
    emit('navigate', 'leads')
  } else if (kind === 'write_blocked_groups') {
    store.groupDirPresetFilter = { scope: 'write_blocked' }
    emit('navigate', 'group_directory')
  } else if (kind === 'depleted_standby') {
    const tags: string[] = Array.isArray(riskReport.value?.channel_summary?.depleted_standby_tags)
      ? riskReport.value!.channel_summary.depleted_standby_tags
      : []
    store.accountsPresetFilter = { status: 'valid', sortBy: 'health_desc' }
    if (tags.length > 0) {
      toast(
        `已筛选健康可用账号，请为合适账号补打热备标签：${tags.slice(0, 4).map((t) => `#${t}`).join('、')}`,
        'info',
      )
    }
    emit('navigate', 'accounts')
  } else if (kind === 'role_gaps') {
    store.rolesPresetStatus = 'degraded'
    emit('navigate', 'roles')
  } else {
    store.accountsPresetFilter = { openProxyPool: true }
    emit('navigate', 'accounts')
  }
}

const isSupportRole = computed(() => store.role === 'support')
const runningTasks = computed(() =>
  store.tasks.filter((t) => ['执行中', '正在停止'].includes(t.status)),
)
const recentTasks = computed(() => store.tasks.slice(0, 5))
const dailyStats = computed(() => store.dashboard?.daily_stats || [])
const opBreakdown = computed(() => store.dashboard?.op_breakdown || [])
const deadGroups = computed(() => store.dashboard?.dead_groups || [])
const leadFunnel = computed(() => store.dashboard?.lead_funnel || null)
const dueFollowUps = computed(() => store.dashboard?.due_follow_ups || 0)
const pendingRoleDrafts = computed(
  () => (store.roleDigestDrafts || []).filter((d) => d.status === 'pending').length,
)
const highRiskRoleConflicts = computed(
  () => (store.roleConflicts || []).filter((c) => c.severity === 'high').length,
)
function openPendingRoleDrafts() {
  store.rolesOpenDrafts = true
  emit('navigate', 'roles')
}
const proxyPoolSummary = computed(() => store.dashboard?.proxy_pool_summary || null)
const todayQuotas = computed(() => store.dashboard?.today_quotas || [])
const proxyOverloads = computed(() => store.dashboard?.proxy_overloads || [])
const topAutoReplyRules = computed(() => store.dashboard?.top_auto_reply_rules || [])
const botsSummary = computed(() => store.dashboard?.bots_summary || null)
const botInboxUnread = computed(() => botsSummary.value?.inbox_unread_count || 0)
const omniSummary = computed(() => store.dashboard?.omni_summary || null)
const phoneResolveSummary = computed(() => store.dashboard?.phone_resolve_summary || null)

function openOmnichannelPreset(preset: {
  subTab?: 'inbox' | 'channels' | 'crm_macros'
  status?: 'open' | 'pending' | 'snoozed' | 'resolved' | 'all'
  scope?: 'all' | 'mine' | 'unassigned'
}) {
  store.omniPresetFilter = preset
  emit('navigate', 'omnichannel')
}

function openBotChatInbox() {
  store.botsPresetAction = { openChatInbox: true, chatInboxAllUnread: botInboxUnread.value > 0 }
  emit('navigate', 'bots')
}

const currentDays = computed(() => store.dashboard?.days || store.dashboardDays || 7)
const maxDailyTotal = computed(() => Math.max(1, ...dailyStats.value.map((d) => d.total)))
const rangeTotal = computed(() => dailyStats.value.reduce((acc, d) => acc + d.total, 0))
const rangeSucceeded = computed(() => dailyStats.value.reduce((acc, d) => acc + d.succeeded, 0))
const rangeRate = computed(() =>
  rangeTotal.value > 0 ? Math.round((rangeSucceeded.value / rangeTotal.value) * 100) : 0,
)
const totalAutoReplyHits = computed(() =>
  topAutoReplyRules.value.reduce((acc, r) => acc + (r.hit_count || 0), 0),
)

const avgAccountHealth = computed(() => {
  if (store.accounts.length === 0) return null
  const density = computeActiveProxyDensity(store.accounts, store.settings)
  const qMap = new Map(todayQuotas.value.map((q) => [q.account_id, q]))
  let sum = 0
  for (const a of store.accounts) {
    const k = resolveAccountProxyEndpointKey(a.connection, store.settings)
    const shareCnt = !isAccountUnavailable(a.status) && k ? density.get(k) || 0 : 0
    sum += computeAccountHealthScore(a, shareCnt, qMap.get(a.id)).score
  }
  return Math.round(sum / store.accounts.length)
})

const networkSummary = computed(() =>
  store.settings?.proxy_mode === 'proxy'
    ? `${store.settings.proxy_type.toUpperCase()} ${store.settings.proxy_host}:${store.settings.proxy_port}`
    : '直连模式',
)

const quickLinks = computed(() => {
  if (isSupportRole.value) {
    return [
      { key: 'history', label: '聚合收件箱', icon: Inbox },
      { key: 'omnichannel', label: '全渠道客服', icon: Globe },
      { key: 'auto_reply', label: 'AI 自动回复', icon: Bot },
    ]
  }
  return [
    { key: 'omnichannel', label: '全渠道社媒', icon: Globe },
    { key: 'phone_invite', label: '筛号与拉群', icon: Phone },
    { key: 'bots', label: 'Bot 矩阵', icon: Bot },
    { key: 'warmup', label: '自动养号', icon: Flame },
    { key: 'join', label: '批量加群', icon: UserPlus },
    { key: 'channel_relay', label: '频道搬运', icon: Repeat },
    { key: 'leads', label: '线索 CRM', icon: Crosshair },
    { key: 'direct_keyword', label: '关键词监听', icon: Radio },
    { key: 'group_directory', label: '群组资产库', icon: FolderKanban },
  ]
})

function openDueFollowUps() {
  store.historyOpenInbox = true
  store.historyOpenFollowUp = true
  emit('navigate', 'history')
}

function drillAccounts(filter: AccountsPresetFilter) {
  if (isSupportRole.value) return
  store.accountsPresetFilter = filter
  emit('navigate', 'accounts')
}

function drillLeads(filter: LeadsPresetFilter) {
  if (isSupportRole.value) return
  store.leadsPresetFilter = filter
  emit('navigate', 'leads')
}

async function selectDays(d: 7 | 14 | 30) {
  if (switchingDays.value || currentDays.value === d) return
  switchingDays.value = true
  try {
    await refreshDashboard(d, true)
  } catch (e: any) {
    toast(e?.message || '切换统计周期失败', 'error')
  } finally {
    switchingDays.value = false
  }
}

function focusAnalyticsTab(tab: AnalyticsTabKey) {
  activeAnalyticsTab.value = tab
  const el = document.getElementById('dashboard-analytics-deck')
  if (el) el.scrollIntoView({ behavior: 'smooth', block: 'start' })
}

async function rebalanceOverloadedProxies() {
  if (rebalancingProxies.value || proxyOverloads.value.length === 0) return
  rebalancingProxies.value = true
  try {
    const ok = await askConfirm({
      title: '一键均衡分流过载代理节点',
      message: `当前有 ${proxyOverloads.value.length} 个代理出口挂载 ≥ 4 个账号。系统将把独立代理节点的超额账号（保留每节点 ≤ 3 号）自动迁往代理池内负载最轻且测速健康的空闲节点，并重置对应长连接。确认执行？`,
      confirmText: '立即均衡分流',
    })
    if (!ok || isUnmounted) return
    const res = await api.rebalanceOverloadedProxies(3)
    if (isUnmounted) return
    if (res.rebalanced > 0) {
      const remHint =
        res.remaining_overloaded > 0
          ? `（池内空闲健康节点不足，仍有 ${res.remaining_overloaded} 个节点超载，请补充代理后重试）`
          : '，所有独立代理节点已降至安全负载（≤3 号/IP）'
      toast(
        `已自动分流迁移 ${res.rebalanced} 个账号${remHint}`,
        res.remaining_overloaded > 0 ? 'info' : 'success',
      )
    } else if (res.remaining_overloaded > 0) {
      toast('暂无负载未满（< 3 号）的健康空闲代理节点可供迁出，请先在代理池导入并测速新节点', 'info')
    } else {
      toast('未检测到独立代理节点超额（若预警来自全局代理，请打开代理池为账号分配独立节点）', 'info')
    }
    await refreshAll()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '代理均衡分流失败', 'error')
  } finally {
    if (!isUnmounted) rebalancingProxies.value = false
  }
}
</script>

<template>
  <div class="space-y-4">
    <!-- ================================================================ -->
    <!-- Zone 0: 待处理异常告警条（仅实际存在风险/待办时浮出，零常态噪音）    -->
    <!-- ================================================================ -->
    <div
      v-if="dueFollowUps > 0"
      class="flex flex-wrap items-center justify-between gap-3 rounded-[11px] border border-amber-300/70 bg-amber-500/[0.08] px-4 py-2.5 text-xs text-amber-900 dark:border-amber-400/35 dark:bg-amber-500/10 dark:text-amber-200"
    >
      <div class="flex items-center gap-2.5">
        <Bell class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-300" />
        <span>
          <strong class="font-semibold">有 {{ dueFollowUps }} 条预约客户回访已到期</strong>
          <span class="ml-1.5 opacity-80">建议优先进入聚合收件箱处理</span>
        </span>
      </div>
      <button
        type="button"
        class="btn btn-xs !border-amber-500/60 !bg-amber-600 !text-white hover:!bg-amber-700"
        @click="openDueFollowUps"
      >
        <Inbox class="h-3.5 w-3.5" />
        立即处理待回访
      </button>
    </div>

    <div
      v-if="!isSupportRole && botInboxUnread > 0"
      class="flex flex-wrap items-center justify-between gap-3 rounded-[11px] border border-amber-300/70 bg-amber-500/[0.08] px-4 py-2.5 text-xs text-amber-900 dark:border-amber-400/35 dark:bg-amber-500/10 dark:text-amber-200"
    >
      <div class="flex items-center gap-2.5">
        <Bot class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-300" />
        <span>
          <strong class="font-semibold">有 {{ botInboxUnread }} 条托管 Bot 客服消息尚未阅读或人工回复</strong>
          <span class="ml-1.5 opacity-80">支持跨矩阵统一回复、引用气泡、发图片/文件与一键录入 CRM</span>
        </span>
      </div>
      <button
        type="button"
        class="btn btn-xs !border-amber-500/60 !bg-amber-600 !text-white hover:!bg-amber-700"
        @click="openBotChatInbox"
      >
        <Bot class="h-3.5 w-3.5" />
        进入 Bot 客服台
      </button>
    </div>

    <div
      v-if="
        omniSummary &&
        (omniSummary.inboxes_error > 0 ||
          (omniSummary.sla_overdue_conversations || 0) > 0 ||
          omniSummary.unassigned_conversations > 0 ||
          omniSummary.unread_messages > 0)
      "
      class="flex flex-wrap items-center justify-between gap-3 rounded-[11px] border px-4 py-2.5 text-xs"
      :class="
        omniSummary.inboxes_error > 0 || (omniSummary.sla_overdue_conversations || 0) > 0
          ? 'border-rose-300/70 bg-rose-500/[0.08] text-rose-900 dark:border-rose-400/35 dark:bg-rose-500/10 dark:text-rose-200'
          : 'border-sky-300/70 bg-sky-500/[0.08] text-sky-900 dark:border-sky-400/35 dark:bg-sky-500/10 dark:text-sky-200'
      "
    >
      <div class="flex flex-wrap items-center gap-2.5">
        <Globe class="h-4 w-4 shrink-0" />
        <span>
          <strong class="font-semibold">
            全渠道社媒客服：
            <template v-if="omniSummary.inboxes_error > 0">
              {{ omniSummary.inboxes_error }} 个渠道异常
            </template>
            <template v-else-if="(omniSummary.sla_overdue_conversations || 0) > 0">
              {{ omniSummary.sla_overdue_conversations }} 条会话超 30 分钟未回复
            </template>
            <template v-else-if="omniSummary.unassigned_conversations > 0">
              {{ omniSummary.unassigned_conversations }} 个会话待认领
            </template>
            <template v-else>
              {{ omniSummary.unread_messages }} 条未读客户消息
            </template>
          </strong>
          <span class="ml-1.5 opacity-80">
            待处理 {{ omniSummary.open_conversations }} · 未读 {{ omniSummary.unread_messages }}
            <template v-if="(omniSummary.sla_overdue_conversations || 0) > 0 && omniSummary.inboxes_error > 0">
              · SLA 超时 {{ omniSummary.sla_overdue_conversations }}
            </template>
            <template v-if="omniSummary.avg_csat !== null">
              · CSAT {{ omniSummary.avg_csat }}/5
            </template>
          </span>
        </span>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          v-if="omniSummary.inboxes_error > 0 && !isSupportRole"
          type="button"
          class="btn btn-xs !border-rose-500/60 !bg-rose-600 !text-white hover:!bg-rose-700"
          @click="openOmnichannelPreset({ subTab: 'channels' })"
        >
          排查异常渠道
        </button>
        <button
          type="button"
          class="btn btn-xs !border-sky-500/60 !bg-sky-600 !text-white hover:!bg-sky-700"
          @click="
            openOmnichannelPreset({
              subTab: 'inbox',
              status: 'open',
              scope: omniSummary.unassigned_conversations > 0 ? 'unassigned' : 'all',
            })
          "
        >
          <Globe class="h-3.5 w-3.5" />
          进入全渠道收件箱
        </button>
      </div>
    </div>

    <div
      v-if="!isSupportRole && (pendingRoleDrafts > 0 || highRiskRoleConflicts > 0)"
      class="flex flex-wrap items-center justify-between gap-3 rounded-[11px] border border-amber-300/70 bg-amber-500/[0.08] px-4 py-2.5 text-xs text-amber-900 dark:border-amber-400/35 dark:bg-amber-500/10 dark:text-amber-200"
    >
      <div class="flex flex-wrap items-center gap-2.5">
        <UserCheck class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-300" />
        <span>
          <strong v-if="pendingRoleDrafts > 0" class="font-semibold">
            有 {{ pendingRoleDrafts }} 份每日简报草稿待人工审核发布
          </strong>
          <strong v-else class="font-semibold">
            账号角色矩阵检测到 {{ highRiskRoleConflicts }} 个账号同时担任拉群与活跃角色
          </strong>
          <span v-if="pendingRoleDrafts > 0 && highRiskRoleConflicts > 0" class="ml-1.5 opacity-85">
            · 另有 {{ highRiskRoleConflicts }} 个高风险角色混用冲突提醒
          </span>
        </span>
      </div>
      <div class="flex items-center gap-1.5">
        <button
          v-if="pendingRoleDrafts > 0"
          type="button"
          class="btn btn-xs !border-amber-500/60 !bg-amber-600 !text-white hover:!bg-amber-700"
          @click="openPendingRoleDrafts"
        >
          立即审核草稿
        </button>
        <button
          v-if="highRiskRoleConflicts > 0"
          type="button"
          class="btn btn-xs"
          @click="drillAccounts({ status: 'role_conflict' })"
        >
          定位冲突号
        </button>
        <button type="button" class="btn btn-xs" @click="emit('navigate', 'roles')">
          查看角色矩阵
        </button>
      </div>
    </div>

    <div
      v-if="!isSupportRole && proxyOverloads.length > 0"
      class="rounded-[11px] border border-rose-300/65 bg-rose-50/60 px-4 py-2.5 text-xs dark:border-rose-500/35 dark:bg-rose-500/10"
    >
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="flex items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
          <span class="font-semibold text-rose-800 dark:text-rose-200">
            {{ proxyOverloads.length }} 个代理节点挂载 ≥ 4 个账号（存在连坐风控风险）
          </span>
          <button
            type="button"
            class="text-[11px] font-medium text-rose-700 underline underline-offset-2 dark:text-rose-300"
            @click="showOverloadDetails = !showOverloadDetails"
          >
            {{ showOverloadDetails ? '收起明细' : '查看节点' }}
          </button>
        </div>
        <div class="flex items-center gap-1.5">
          <button
            type="button"
            class="btn btn-xs !border-rose-400/60 !bg-rose-600 !text-white hover:!bg-rose-700"
            :disabled="rebalancingProxies"
            @click="rebalanceOverloadedProxies"
          >
            <Shuffle class="h-3 w-3" />
            {{ rebalancingProxies ? '分流中…' : '一键均衡分流' }}
          </button>
          <button type="button" class="btn btn-xs" @click="drillAccounts({ openProxyPool: true })">
            代理资产池
          </button>
        </div>
      </div>
      <div v-if="showOverloadDetails" class="mt-2.5 grid grid-cols-1 gap-2 border-t border-rose-200/70 pt-2.5 dark:border-rose-500/20 md:grid-cols-2 lg:grid-cols-3">
        <button
          v-for="p in proxyOverloads.slice(0, 6)"
          :key="p.endpoint"
          type="button"
          class="cursor-pointer rounded-[8px] border border-rose-200/80 bg-[var(--surface)] px-3 py-2 text-left transition hover:border-rose-400 dark:border-rose-500/25"
          @click="drillAccounts({ proxyHost: p.endpoint })"
        >
          <div class="flex items-center justify-between gap-2">
            <span class="mono truncate font-semibold text-[var(--ink)]">{{ p.endpoint }}</span>
            <span class="badge badge-red shrink-0 !px-1.5 !py-0 !text-[10px] tabular-nums">{{ p.bound_accounts }} 号</span>
          </div>
          <div class="mt-0.5 truncate text-[11px] text-[var(--muted)]">
            {{ p.account_labels.slice(0, 4).join(' · ') }}{{ p.bound_accounts > 4 ? ` 等 ${p.bound_accounts} 号` : '' }}
          </div>
        </button>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Zone 1: 顶部精简指令条（环境遥测 + 周期切换 + 核心动作）            -->
    <!-- ================================================================ -->
    <section class="card flex flex-wrap items-center justify-between gap-3 px-4 py-3">
      <div class="flex flex-wrap items-center gap-x-2.5 gap-y-1 text-xs">
        <span class="inline-flex items-center gap-1.5 font-semibold text-[var(--ink)]">
          <span
            class="h-2 w-2 rounded-full"
            :class="runningTasks.length > 0 ? 'animate-pulse bg-[var(--accent)]' : 'bg-emerald-500'"
          ></span>
          {{ runningTasks.length > 0 ? `运行中 ${runningTasks.length} 项任务` : '系统运行就绪' }}
        </span>
        <span class="text-[var(--line)]">|</span>
        <span
          class="mono text-[11.5px] text-[var(--muted)]"
          :title="`数据目录：${store.dashboard?.data_dir || '/data'} · 存储：${store.dashboard?.db_label || 'SQLite'}`"
        >
          v{{ store.dashboard?.version || '0.5.0' }} · {{ store.dashboard?.db_backend === 'mysql' ? 'MySQL' : 'SQLite' }} · {{ networkSummary }}
        </span>
        <span class="hidden text-[var(--line)] sm:inline">|</span>
        <span class="hidden text-[11.5px] text-[var(--muted)] tabular-nums sm:inline">
          话术 {{ store.templates.length }} · 定时 {{ store.dashboard?.schedules_active ?? 0 }}
          <template v-if="botsSummary && botsSummary.total > 0">
            ·
            <button
              type="button"
              class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
              @click="emit('navigate', 'bots')"
            >
              Bot {{ botsSummary.polling + (botsSummary.webhook_hosted || 0) }}/{{ botsSummary.total }} 托管中 ({{ botsSummary.subscribers }} 订阅)
            </button>
          </template>
          <template v-if="omniSummary && omniSummary.inboxes_total > 0">
            ·
            <button
              type="button"
              class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
              @click="openOmnichannelPreset({ subTab: 'inbox', status: 'open' })"
            >
              全渠道 {{ omniSummary.inboxes_active }}/{{ omniSummary.inboxes_total }} 在线 ({{ omniSummary.open_conversations }} 待办)
            </button>
          </template>
          <template v-if="!isSupportRole && phoneResolveSummary && phoneResolveSummary.total_checked > 0">
            ·
            <button
              type="button"
              class="cursor-pointer font-medium text-[var(--accent)] hover:underline"
              @click="store.phoneInviteOpenTab = 'resolve'; emit('navigate', 'phone_invite')"
            >
              筛号命中 {{ phoneResolveSummary.matched }}/{{ phoneResolveSummary.total_checked }}
            </button>
          </template>
        </span>
      </div>

      <div class="flex flex-wrap items-center gap-2">
        <div class="segmented" aria-label="统计周期切换">
          <button
            v-for="d in ([7, 14, 30] as const)"
            :key="d"
            type="button"
            class="segmented-btn !px-2.5 !py-1 !text-[11.5px]"
            :class="{ 'segmented-btn-active': currentDays === d }"
            :disabled="switchingDays"
            @click="selectDays(d)"
          >
            {{ d }}天
          </button>
        </div>
        <template v-if="isSupportRole">
          <button type="button" class="btn btn-primary btn-sm" @click="emit('navigate', 'history')">
            <Inbox class="h-3.5 w-3.5" />
            聚合收件箱
          </button>
          <button type="button" class="btn btn-sm" @click="emit('navigate', 'auto_reply')">
            <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
            AI 自动回复
          </button>
        </template>
        <template v-else>
          <button type="button" class="btn btn-sm" @click="openRiskReportModal(currentDays)">
            <FileText class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
            风控溯源 / 周报
          </button>
          <button type="button" class="btn btn-sm" @click="openDiagnosticsModal">
            <ShieldCheck class="h-3.5 w-3.5 text-emerald-600 dark:text-emerald-400" />
            运行体检
          </button>
          <button type="button" class="btn btn-primary btn-sm" @click="emit('navigate', 'accounts')">
            <UserPlus class="h-3.5 w-3.5" />
            接入账号
          </button>
          <button type="button" class="btn btn-sm" @click="emit('navigate', 'broadcast')">
            <Send class="h-3.5 w-3.5 text-[var(--accent)]" />
            新建群发
          </button>
          <button type="button" class="btn btn-sm" @click="emit('navigate', 'history')">
            <Inbox class="h-3.5 w-3.5" />
            收件箱
          </button>
        </template>
      </div>
    </section>

    <!-- ================================================================ -->
    <!-- Zone 1B: 4 枚统一视觉权重的 核心 KPI 指标卡                         -->
    <!-- ================================================================ -->
    <section class="grid grid-cols-1 gap-3.5 sm:grid-cols-2 xl:grid-cols-4">
      <!-- KPI 1: 账号矩阵 -->
      <button
        type="button"
        class="card-interactive group flex flex-col justify-between p-4 text-left"
        @click="emit('navigate', isSupportRole ? 'history' : 'accounts')"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-[var(--muted)]">账号矩阵</span>
          <span class="flex h-7 w-7 items-center justify-center rounded-[8px] bg-[var(--surface-alt)] text-[var(--ink-secondary)] transition-colors group-hover:text-[var(--accent)]">
            <Users class="h-3.5 w-3.5" />
          </span>
        </div>
        <div class="mt-3 flex items-baseline gap-2">
          <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
            {{ store.dashboard?.accounts_total ?? 0 }}
          </span>
          <span
            v-if="avgAccountHealth !== null"
            class="badge !px-1.5 !py-0 !text-[10.5px] tabular-nums"
            :class="avgAccountHealth >= 75 ? 'badge-green' : avgAccountHealth >= 50 ? 'badge-amber' : 'badge-red'"
            :title="!isSupportRole ? '点击按健康分从低到高排查风险账号' : ''"
            @click.stop="!isSupportRole && drillAccounts({ status: avgAccountHealth < 70 ? 'low_health' : 'all', sortBy: 'health_asc' })"
          >
            均分 {{ avgAccountHealth }}
          </span>
        </div>
        <div class="mt-2.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11.5px] text-[var(--muted)] tabular-nums">
          <span class="text-emerald-600 dark:text-emerald-400">可用 {{ store.dashboard?.accounts_valid ?? 0 }}</span>
          <span>·</span>
          <span
            :class="!isSupportRole && (store.dashboard?.accounts_restricted ?? 0) > 0 ? 'text-amber-600 underline decoration-amber-400/50 underline-offset-2 dark:text-amber-400' : ''"
            @click.stop="!isSupportRole && (store.dashboard?.accounts_restricted ?? 0) > 0 && drillAccounts({ status: 'restricted' })"
          >
            受限 {{ store.dashboard?.accounts_restricted ?? 0 }}
          </span>
          <template v-if="(store.dashboard?.accounts_invalid ?? 0) > 0">
            <span>·</span>
            <span
              class="text-rose-600 dark:text-rose-400"
              :class="!isSupportRole ? 'underline decoration-rose-400/50 underline-offset-2' : ''"
              @click.stop="!isSupportRole && drillAccounts({ status: 'invalid' })"
            >
              异常 {{ store.dashboard?.accounts_invalid }}<template v-if="(store.dashboard?.accounts_frozen ?? 0) > 0">(冻{{ store.dashboard?.accounts_frozen }})</template>
            </span>
          </template>
        </div>
      </button>

      <!-- KPI 2: 任务调度 -->
      <button
        type="button"
        class="card-interactive group flex flex-col justify-between p-4 text-left"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-[var(--muted)]">运行中任务</span>
          <span class="flex h-7 w-7 items-center justify-center rounded-[8px] bg-[var(--surface-alt)] text-[var(--ink-secondary)] transition-colors group-hover:text-[var(--accent)]">
            <Activity class="h-3.5 w-3.5" />
          </span>
        </div>
        <div class="mt-3 flex items-baseline gap-2">
          <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
            {{ runningTasks.length }}
          </span>
          <span
            v-if="(store.dashboard?.tasks_recoverable ?? 0) > 0"
            class="badge badge-amber !px-1.5 !py-0 !text-[10.5px] tabular-nums"
          >
            待恢复 {{ store.dashboard?.tasks_recoverable }}
          </span>
        </div>
        <div class="mt-2.5 flex items-center gap-2 text-[11.5px] text-[var(--muted)] tabular-nums">
          <span>累计 {{ store.dashboard?.tasks_total ?? 0 }} 个任务</span>
          <span>·</span>
          <span>断点续跑 {{ store.dashboard?.tasks_recoverable ?? 0 }}</span>
        </div>
      </button>

      <!-- KPI 3: 转化与触达（管理/运营：CRM 线索 + 私信去重；客服：预约客户回访待办） -->
      <button
        type="button"
        class="card-interactive group flex flex-col justify-between p-4 text-left"
        @click="isSupportRole ? (dueFollowUps > 0 ? openDueFollowUps() : emit('navigate', 'history')) : drillLeads({ tab: 'pool' })"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-[var(--muted)]">
            {{ isSupportRole ? '预约客户回访' : 'CRM 线索与触达' }}
          </span>
          <span class="flex h-7 w-7 items-center justify-center rounded-[8px] bg-[var(--surface-alt)] text-[var(--ink-secondary)] transition-colors group-hover:text-[var(--accent)]">
            <Bell v-if="isSupportRole" class="h-3.5 w-3.5" />
            <Crosshair v-else class="h-3.5 w-3.5" />
          </span>
        </div>
        <template v-if="isSupportRole">
          <div class="mt-3 flex items-baseline gap-2">
            <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
              {{ dueFollowUps }}
            </span>
            <span
              class="badge !px-1.5 !py-0 !text-[10.5px]"
              :class="dueFollowUps > 0 ? 'badge-amber' : 'badge-green'"
            >
              {{ dueFollowUps > 0 ? '到期需处理' : '暂无逾期' }}
            </span>
          </div>
          <div class="mt-2.5 text-[11.5px] text-[var(--muted)] tabular-nums">
            {{ dueFollowUps > 0 ? '点击直达待回访会话列表' : '点击进入聚合收件箱接待客户' }}
          </div>
        </template>
        <template v-else>
          <div class="mt-3 flex items-baseline gap-2">
            <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
              {{ leadFunnel?.total ?? 0 }}
            </span>
            <span
              v-if="leadFunnel && leadFunnel.total > 0"
              class="badge !px-1.5 !py-0 !text-[10.5px] tabular-nums"
              :class="leadFunnel.conversion_rate_pct > 0 ? 'badge-green' : 'badge-gray'"
            >
              转化 {{ leadFunnel.conversion_rate_pct.toFixed(1) }}%
            </span>
          </div>
          <div class="mt-2.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11.5px] text-[var(--muted)] tabular-nums">
            <span>回复 {{ leadFunnel ? leadFunnel.reply_rate_pct.toFixed(1) : '0.0' }}%</span>
            <span>·</span>
            <span
              class="underline decoration-[var(--line)] underline-offset-2 hover:text-[var(--ink)]"
              @click.stop="emit('navigate', 'direct_watch')"
            >
              去重已发 {{ store.dashboard?.dedup_sent ?? store.dedup.sent }}
            </span>
          </div>
        </template>
      </button>

      <!-- KPI 4: 资产与风控健康（代理池 + 死群 / 客服自动回复） -->
      <button
        type="button"
        class="card-interactive group flex flex-col justify-between p-4 text-left"
        :class="!isSupportRole && ((proxyPoolSummary?.failed ?? 0) > 0 || deadGroups.length > 0) ? '!border-amber-400/50' : ''"
        @click="isSupportRole ? emit('navigate', 'auto_reply') : drillAccounts({ openProxyPool: true })"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-[var(--muted)]">
            {{ isSupportRole ? 'AI 自动回复值守' : '代理池与风控' }}
          </span>
          <span class="flex h-7 w-7 items-center justify-center rounded-[8px] bg-[var(--surface-alt)] text-[var(--ink-secondary)] transition-colors group-hover:text-[var(--accent)]">
            <ShieldCheck class="h-3.5 w-3.5" />
          </span>
        </div>
        <template v-if="isSupportRole">
          <div class="mt-3 flex items-baseline gap-2">
            <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
              {{ store.dashboard?.auto_reply_rules_active ?? 0 }}
            </span>
            <span class="text-[11.5px] text-[var(--muted)]">启用规则</span>
          </div>
          <div class="mt-2.5 text-[11.5px] text-[var(--muted)] tabular-nums">
            累计命中 {{ totalAutoReplyHits }} 次
          </div>
        </template>
        <template v-else>
          <div class="mt-3 flex items-baseline gap-2">
            <span class="tabular-nums text-[32px] font-bold leading-none tracking-[-0.03em] text-[var(--ink)]">
              {{ proxyPoolSummary?.ok ?? 0 }}<span class="text-[16px] font-medium text-[var(--muted)]">/{{ proxyPoolSummary?.total ?? 0 }}</span>
            </span>
            <span
              v-if="(proxyPoolSummary?.failed ?? 0) > 0"
              class="badge badge-red !px-1.5 !py-0 !text-[10.5px] tabular-nums"
            >
              {{ proxyPoolSummary?.failed }} 失效
            </span>
            <span
              v-else-if="(proxyPoolSummary?.total ?? 0) === 0"
              class="badge badge-gray !px-1.5 !py-0 !text-[10.5px]"
            >
              直连
            </span>
            <span
              v-else-if="(proxyPoolSummary?.ok ?? 0) === 0 && (proxyPoolSummary?.untested ?? 0) > 0"
              class="badge badge-amber !px-1.5 !py-0 !text-[10.5px]"
            >
              待测速
            </span>
            <span v-else class="badge badge-green !px-1.5 !py-0 !text-[10.5px]">
              {{ (proxyPoolSummary?.untested ?? 0) > 0 ? '部分健康' : '全部健康' }}
            </span>
          </div>
          <div class="mt-2.5 flex items-center gap-2 text-[11.5px] text-[var(--muted)] tabular-nums">
            <span>待测 {{ proxyPoolSummary?.untested ?? 0 }}</span>
            <span>·</span>
            <span
              :class="deadGroups.length > 0 ? 'font-medium text-amber-600 dark:text-amber-400' : ''"
              @click.stop="focusAnalyticsTab('risk')"
            >
              死群 {{ deadGroups.length }}
            </span>
            <span>·</span>
            <span :class="proxyOverloads.length > 0 ? 'font-medium text-rose-600 dark:text-rose-400' : ''">
              超载IP {{ proxyOverloads.length }}
            </span>
          </div>
        </template>
      </button>
    </section>

    <!-- ================================================================ -->
    <!-- Zone 2: 主工作区（左 7 列操作趋势柱图 + 右 5 列最近任务与快捷入口）  -->
    <!-- ================================================================ -->
    <section class="grid grid-cols-1 gap-4 lg:grid-cols-12">
      <!-- 7 列：近 N 天操作与成功率趋势 -->
      <div class="card flex flex-col justify-between p-5 lg:col-span-7">
        <div class="mb-4 flex flex-wrap items-start justify-between gap-2">
          <div>
            <h3 class="text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">
              近 {{ currentDays }} 天执行与成功率趋势
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)] tabular-nums">
              总操作 <strong class="text-[var(--ink)]">{{ rangeTotal }}</strong> · 成功
              <strong class="text-[var(--accent)]">{{ rangeSucceeded }}</strong> · 成功率
              <strong class="text-[var(--ink)]">{{ rangeRate }}%</strong>
            </p>
          </div>
          <div class="flex items-center gap-3">
            <div class="flex items-center gap-2.5 text-[11px] text-[var(--muted)]">
              <span class="inline-flex items-center gap-1">
                <span class="h-2 w-2 rounded-full bg-[var(--accent)]"></span>成功
              </span>
              <span class="inline-flex items-center gap-1">
                <span class="h-2 w-2 rounded-full bg-rose-500/80"></span>失败
              </span>
            </div>
            <button
              v-if="!isSupportRole"
              type="button"
              class="btn btn-xs"
              @click="emit('navigate', 'logs')"
            >
              审计日志
            </button>
          </div>
        </div>

        <div
          v-if="dailyStats.length === 0"
          class="flex h-44 items-center justify-center rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 text-xs text-[var(--muted)]"
        >
          当前统计周期内暂无每日操作流水
        </div>
        <div
          v-else
          class="grid h-44 items-end rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 pb-3 pt-4"
          :class="dailyStats.length > 14 ? 'gap-1' : 'gap-2.5'"
          :style="{ gridTemplateColumns: `repeat(${Math.max(1, dailyStats.length)}, minmax(0, 1fr))` }"
        >
          <div
            v-for="(d, idx) in dailyStats"
            :key="d.date"
            class="flex h-full flex-col items-center justify-end gap-1"
            :title="`${d.date}：总计 ${d.total}，成功 ${d.succeeded}，失败 ${d.failed}，跳过/其他 ${Math.max(0, d.total - d.succeeded - d.failed)}`"
          >
            <span class="h-3.5 leading-[14px] whitespace-nowrap tabular-nums text-[10px] font-semibold text-[var(--muted)]">
              {{ dailyStats.length <= 14 || d.total > 0 ? (d.total || '\u00a0') : '\u00a0' }}
            </span>
            <div class="flex w-full max-w-[28px] flex-1 items-end">
              <div
                class="flex w-full flex-col justify-end overflow-hidden rounded-[5px] transition-all duration-300"
                :class="d.total > 0 ? 'bg-slate-400/35 dark:bg-slate-500/35' : 'bg-[var(--line)]'"
                :style="{ height: d.total > 0 ? `${Math.max(12, Math.round((d.total / maxDailyTotal) * 100))}%` : '3px' }"
              >
                <div
                  v-if="d.failed > 0"
                  class="w-full bg-rose-500/85"
                  :style="{ height: `${Math.round((d.failed / Math.max(1, d.total)) * 100)}%` }"
                ></div>
                <div
                  v-if="d.succeeded > 0"
                  class="w-full bg-[var(--accent)]"
                  :style="{ height: `${Math.round((d.succeeded / Math.max(1, d.total)) * 100)}%` }"
                ></div>
              </div>
            </div>
            <span class="mono h-3.5 leading-[14px] whitespace-nowrap tabular-nums text-[9.5px] text-[var(--muted)]">
              {{
                dailyStats.length <= 14 || idx === 0 || idx === dailyStats.length - 1 || idx % 5 === 0
                  ? d.date.slice(5)
                  : '\u00a0'
              }}
            </span>
          </div>
        </div>

        <!-- 内联操作分类摘要（有执行记录时呈现） -->
        <div v-if="opBreakdown.length > 0" class="mt-3 flex flex-wrap items-center gap-2 border-t border-[var(--line-subtle)] pt-3 text-[11.5px] tabular-nums">
          <span class="text-[var(--muted)]">分类分布：</span>
          <span
            v-for="op in opBreakdown.slice(0, 5)"
            :key="op.category"
            class="inline-flex items-center gap-1 rounded-[7px] bg-[var(--surface-alt)] px-2 py-0.5 text-[var(--ink-secondary)]"
          >
            <span>{{ op.category }}</span>
            <strong class="text-[var(--ink)]">{{ op.total }}</strong>
            <span class="text-[10.5px] text-[var(--muted)]">({{ op.total > 0 ? Math.round((op.succeeded / op.total) * 100) : 0 }}%)</span>
          </span>
        </div>
      </div>

      <!-- 5 列：最近任务动态 + 精简快捷入口 -->
      <div class="card flex flex-col justify-between p-5 lg:col-span-5">
        <div>
          <div class="mb-3.5 flex items-center justify-between gap-2">
            <h3 class="text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">最近任务动态</h3>
            <button
              type="button"
              class="btn btn-xs"
              @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
            >
              {{ isSupportRole ? '自动回复' : '全部任务' }}
            </button>
          </div>

          <div
            v-if="recentTasks.length === 0"
            class="rounded-[10px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)]/70 px-4 py-6 text-center"
          >
            <p class="text-[13px] font-semibold text-[var(--ink)]">
              {{ isSupportRole ? '暂无自动回复值守任务' : '尚无运行记录' }}
            </p>
            <p class="mt-1 text-xs text-[var(--muted)]">
              {{
                isSupportRole
                  ? '前往聚合收件箱统一接待消息，或在自动回复启用 AI 客服'
                  : '接入协议号 / 扫码登录主号后，即可启动加群、群发、搬运或养号任务'
              }}
            </p>
            <button
              type="button"
              class="btn btn-xs mt-3.5"
              @click="emit('navigate', isSupportRole ? 'history' : 'accounts')"
            >
              {{ isSupportRole ? '打开聚合收件箱' : '前往接入账号' }}
            </button>
          </div>

          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <div
              v-for="t in recentTasks"
              :key="t.id"
              class="flex items-center justify-between gap-2.5 py-2.5"
            >
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-1.5">
                  <span class="truncate text-[12.5px] font-semibold text-[var(--ink)]">{{ t.name }}</span>
                  <span class="badge badge-gray shrink-0 !px-1.5 !py-0 !text-[10px]">{{ taskKindName(t.kind) }}</span>
                </div>
                <div class="mt-0.5 truncate text-[11.5px] text-[var(--muted)]">
                  {{ t.summary }}
                  <span v-if="t.countdown" class="tabular-nums font-semibold text-[var(--accent)]">
                    · {{ t.countdown }}
                  </span>
                </div>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <span class="badge !px-1.5 !py-0 !text-[10.5px]" :class="statusBadgeClass(t.status)">{{ t.status }}</span>
                <button type="button" class="btn btn-xs" @click="store.detailTaskId = t.id">明细</button>
              </div>
            </div>
          </div>
        </div>

        <!-- 底部紧凑快捷芯片栏（替代原 480px 重复侧边栏列表） -->
        <div class="mt-4 border-t border-[var(--line-subtle)] pt-3">
          <div class="mb-2 text-[11px] font-medium text-[var(--muted)]">快捷发起</div>
          <div class="flex flex-wrap gap-1.5">
            <button
              v-for="item in quickLinks"
              :key="item.key"
              type="button"
              class="inline-flex cursor-pointer items-center gap-1.5 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-1.5 text-[11.5px] font-medium text-[var(--ink-secondary)] transition-colors hover:border-[var(--accent-ring)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
              @click="emit('navigate', item.key)"
            >
              <component :is="item.icon" class="h-3.5 w-3.5" />
              <span>{{ item.label }}</span>
              <ArrowUpRight class="h-3 w-3 opacity-60" />
            </button>
          </div>
        </div>
      </div>
    </section>

    <!-- ================================================================ -->
    <!-- Zone 3: 深度分析分页签工作台（4 主题按需切换，告别千字长瀑流）       -->
    <!-- ================================================================ -->
    <DashboardAnalyticsDeck
      id="dashboard-analytics-deck"
      v-model:active-tab="activeAnalyticsTab"
      :current-days="currentDays"
      :is-support-role="isSupportRole"
      @navigate="emit('navigate', $event)"
    />

    <!-- 经营复盘周报 & 毒代理/号段风控溯源弹窗 -->
    <div
      v-if="riskModalOpen"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="closeRiskModal"
    >
      <div class="modal-panel flex max-h-[88vh] w-full max-w-4xl flex-col overflow-hidden">
        <div class="flex flex-wrap items-start justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-4">
          <div>
            <h3 class="flex items-center gap-2 text-[15px] font-semibold text-[var(--ink)]">
              <ShieldAlert class="h-4.5 w-4.5 text-amber-500" />
              <span>全渠道经营复盘 & 毒代理 / 号段风控溯源</span>
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              按代理批次与账号标签号段量化存活率、受限率与掉线率，支持一键导出团队复盘周报
            </p>
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <div class="segmented">
              <button
                v-for="d in ([7, 14, 30] as const)"
                :key="d"
                type="button"
                class="segmented-btn !px-2 !py-1 !text-[11px]"
                :class="{ 'segmented-btn-active': riskDays === d }"
                :disabled="riskLoading"
                @click="openRiskReportModal(d)"
              >
                {{ d }}天
              </button>
            </div>
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="riskExporting"
              @click="exportExecutiveReport('md')"
            >
              <Download class="h-3.5 w-3.5" />
              导出 Markdown 周报
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="riskExporting"
              @click="exportExecutiveReport('csv')"
            >
              <Download class="h-3.5 w-3.5" />
              导出 CSV
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="closeRiskModal">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="flex-1 space-y-4 overflow-y-auto px-5 py-4 text-xs">
          <div v-if="riskLoading && !riskReport" class="py-14 text-center text-[var(--muted)]">
            正在聚合全渠道业务数据与代理/号段风控指标…
          </div>
          <template v-else-if="riskReport">
            <!-- 概览摘要卡片 -->
            <div class="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
              <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3">
                <div class="text-[11px] text-[var(--muted)]">整体账号健康存活率</div>
                <div class="mt-1 text-lg font-bold tabular-nums text-[var(--ink)]">
                  {{ riskReport.overall_survival_pct }}%
                </div>
                <div class="text-[10.5px] text-[var(--muted)] tabular-nums">
                  健康 {{ riskReport.healthy_accounts }} / 受限 {{ riskReport.restricted_accounts }} / 失效 {{ riskReport.dead_accounts }}
                </div>
              </div>
              <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3">
                <div class="text-[11px] text-[var(--muted)]">近 {{ riskReport.days }} 天群发 / 私信成功</div>
                <div class="mt-1 text-lg font-bold tabular-nums text-[var(--ink)]">
                  {{ (riskReport.channel_summary.broadcast_succeeded || 0) + (riskReport.channel_summary.direct_succeeded || 0) }}
                </div>
                <div class="text-[10.5px] text-[var(--muted)] tabular-nums">
                  群发 {{ riskReport.channel_summary.broadcast_succeeded || 0 }} · 私信 {{ riskReport.channel_summary.direct_succeeded || 0 }}
                </div>
              </div>
              <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3">
                <div class="text-[11px] text-[var(--muted)]">拉群 / 筛号 / 角色产出</div>
                <div class="mt-1 text-lg font-bold tabular-nums text-[var(--ink)]">
                  {{ (riskReport.channel_summary.invite_succeeded || 0) + (riskReport.channel_summary.phone_resolve_succeeded || 0) + (riskReport.channel_summary.role_succeeded || 0) }}
                </div>
                <div class="text-[10.5px] text-[var(--muted)] tabular-nums">
                  拉群 {{ riskReport.channel_summary.invite_succeeded || 0 }} · 筛号 {{ riskReport.channel_summary.phone_resolve_succeeded || 0 }} · 角色 {{ riskReport.channel_summary.role_runs || 0 }} 次
                </div>
              </div>
              <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/55 p-3">
                <div class="text-[11px] text-[var(--muted)]">Bot 矩阵活跃订阅 / 累计收发</div>
                <div class="mt-1 text-lg font-bold tabular-nums text-[var(--ink)]">
                  {{ riskReport.channel_summary.bots_active_subscribers || 0 }}
                </div>
                <div class="text-[10.5px] text-[var(--muted)] tabular-nums">
                  收 {{ riskReport.channel_summary.bots_total_received || 0 }} / 发 {{ riskReport.channel_summary.bots_total_sent || 0 }}
                </div>
              </div>
            </div>

            <!-- 实时运维待办与盲区直达条（存在待办时自动高亮） -->
            <div
              v-if="
                (riskReport.channel_summary.omni_inboxes_error || 0) > 0 ||
                (riskReport.channel_summary.omni_unassigned_conversations || 0) > 0 ||
                (riskReport.channel_summary.omni_unread_messages || 0) > 0 ||
                (riskReport.channel_summary.bot_inbox_unread || 0) > 0 ||
                (riskReport.channel_summary.pending_role_drafts || 0) > 0 ||
                (riskReport.channel_summary.unmatched_high_freq_queries || 0) > 0 ||
                (riskReport.channel_summary.broken_relay_sources || 0) > 0 ||
                (riskReport.channel_summary.quota_exhausted_accounts || 0) > 0 ||
                (riskReport.channel_summary.cooling_hot_leads || 0) > 0 ||
                (riskReport.channel_summary.write_blocked_groups || 0) > 0 ||
                (riskReport.channel_summary.depleted_standby_pools || 0) > 0 ||
                (riskReport.channel_summary.role_membership_gaps || 0) > 0 ||
                (riskReport.channel_summary.proxy_patrol_last &&
                  ((riskReport.channel_summary.proxy_patrol_last.fail_count || 0) > 0 ||
                    (riskReport.channel_summary.proxy_patrol_last.migrated_accounts || 0) > 0))
              "
              class="flex flex-wrap items-center justify-between gap-2 rounded-[9px] border border-amber-400/45 bg-amber-50/80 px-3.5 py-2.5 text-xs text-amber-950 dark:border-amber-500/35 dark:bg-amber-500/12 dark:text-amber-100"
            >
              <span class="font-semibold">实时待办与盲区快跳：</span>
              <div class="flex flex-wrap items-center gap-2">
                <button
                  v-if="
                    (riskReport.channel_summary.omni_inboxes_error || 0) > 0 ||
                    (riskReport.channel_summary.omni_unassigned_conversations || 0) > 0 ||
                    (riskReport.channel_summary.omni_unread_messages || 0) > 0
                  "
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('omni_backlog')"
                >
                  全渠道待办 (异常 {{ riskReport.channel_summary.omni_inboxes_error || 0 }} / 未认领 {{ riskReport.channel_summary.omni_unassigned_conversations || 0 }} / 未读 {{ riskReport.channel_summary.omni_unread_messages || 0 }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.bot_inbox_unread || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('bot_unread')"
                >
                  Bot 未读待回 ({{ riskReport.channel_summary.bot_inbox_unread }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.pending_role_drafts || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('role_drafts')"
                >
                  待审简报草稿 ({{ riskReport.channel_summary.pending_role_drafts }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.unmatched_high_freq_queries || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('unmatched')"
                >
                  高频未命中盲区 ({{ riskReport.channel_summary.unmatched_high_freq_queries }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.broken_relay_sources || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('broken_relay')"
                >
                  报错搬运源 ({{ riskReport.channel_summary.broken_relay_sources }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.quota_exhausted_accounts || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('quota_exhausted')"
                >
                  配额触顶账号 ({{ riskReport.channel_summary.quota_exhausted_accounts }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.cooling_hot_leads || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('cooling_hot_leads')"
                >
                  冷却高意向线索 ({{ riskReport.channel_summary.cooling_hot_leads }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.write_blocked_groups || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  @click="jumpFromRiskReportBacklog('write_blocked_groups')"
                >
                  近7日禁言群 ({{ riskReport.channel_summary.write_blocked_groups }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.depleted_standby_pools || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  :title="`枯竭热备标签：${(riskReport.channel_summary.depleted_standby_tags || []).map((t: string) => `#${t}`).join('、')}`"
                  @click="jumpFromRiskReportBacklog('depleted_standby')"
                >
                  枯竭热备池 ({{ riskReport.channel_summary.depleted_standby_pools }}) →
                </button>
                <button
                  v-if="(riskReport.channel_summary.role_membership_gaps || 0) > 0"
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  title="部分已启用角色的执行账号尚未加入目标群，点击直达角色矩阵一键补加群"
                  @click="jumpFromRiskReportBacklog('role_gaps')"
                >
                  角色缺群 ({{ riskReport.channel_summary.role_membership_gaps }}) →
                </button>
                <button
                  v-if="
                    riskReport.channel_summary.proxy_patrol_last &&
                    ((riskReport.channel_summary.proxy_patrol_last.fail_count || 0) > 0 ||
                      (riskReport.channel_summary.proxy_patrol_last.migrated_accounts || 0) > 0)
                  "
                  type="button"
                  class="btn btn-xs !bg-white/85 dark:!bg-amber-950/45"
                  :title="`最近巡检：${riskReport.channel_summary.proxy_patrol_last.checked_at || '-'}`"
                  @click="jumpFromRiskReportBacklog('proxy_patrol')"
                >
                  代理自愈 (坏 {{ riskReport.channel_summary.proxy_patrol_last.fail_count || 0 }} / 迁 {{ riskReport.channel_summary.proxy_patrol_last.migrated_accounts || 0 }}) →
                </button>
              </div>
            </div>

            <!-- 表 1：代理批次风控溯源排行 -->
            <div class="space-y-2">
              <div class="font-semibold text-[var(--ink)]">
                1. 代理批次风控溯源排行（按受限 + 失效风险率从高到低）
              </div>
              <div class="overflow-x-auto rounded-[9px] border border-[var(--line-subtle)]">
                <table class="w-full text-left text-xs">
                  <thead class="bg-[var(--surface-alt)] text-[11px] text-[var(--muted)]">
                    <tr>
                      <th class="px-3 py-2">代理批次 / 备注</th>
                      <th class="px-3 py-2 text-right">节点(坏)</th>
                      <th class="px-3 py-2 text-right">绑号</th>
                      <th class="px-3 py-2 text-right">健康</th>
                      <th class="px-3 py-2 text-right">受限</th>
                      <th class="px-3 py-2 text-right">失效冻结</th>
                      <th class="px-3 py-2 text-right">风险率</th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-[var(--line-subtle)]">
                    <tr v-if="riskReport.proxy_batch_risk.length === 0">
                      <td colspan="7" class="px-3 py-6 text-center text-[var(--muted)]">暂无代理绑定记录</td>
                    </tr>
                    <tr
                      v-for="row in riskReport.proxy_batch_risk"
                      :key="row.group_label"
                      class="hover:bg-[var(--surface-hover)]"
                    >
                      <td class="px-3 py-2 font-medium text-[var(--ink)]">
                        <button
                          type="button"
                          class="inline-flex cursor-pointer items-center gap-1 text-left hover:text-[var(--accent)] hover:underline"
                          title="点击直达代理资产池定位并迁移该代理批次"
                          @click="drillProxyBatchFromRiskReport(row.group_label)"
                        >
                          <span>{{ row.group_label }}</span>
                          <ArrowUpRight class="h-3 w-3 opacity-65" />
                        </button>
                      </td>
                      <td class="px-3 py-2 text-right tabular-nums text-[var(--muted)]">{{ row.proxy_count }} ({{ row.failed_proxies }})</td>
                      <td class="px-3 py-2 text-right tabular-nums">{{ row.bound_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-emerald-600 dark:text-emerald-400">{{ row.healthy_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-amber-600 dark:text-amber-400">{{ row.restricted_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-rose-600 dark:text-rose-400">{{ row.dead_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums">
                        <span
                          class="badge"
                          :class="row.risk_rate_pct >= 30 ? 'badge-red' : row.risk_rate_pct >= 15 ? 'badge-amber' : 'badge-green'"
                        >
                          {{ row.risk_rate_pct }}%
                        </span>
                      </td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>

            <!-- 表 2：账号分组号段存活率排行 -->
            <div class="space-y-2">
              <div class="font-semibold text-[var(--ink)]">
                2. 账号分组号段存活率排行（按存活率从低到高，优先排查异常号段）
              </div>
              <div class="overflow-x-auto rounded-[9px] border border-[var(--line-subtle)]">
                <table class="w-full text-left text-xs">
                  <thead class="bg-[var(--surface-alt)] text-[11px] text-[var(--muted)]">
                    <tr>
                      <th class="px-3 py-2">账号标签号段</th>
                      <th class="px-3 py-2 text-right">总数</th>
                      <th class="px-3 py-2 text-right">健康</th>
                      <th class="px-3 py-2 text-right">受限</th>
                      <th class="px-3 py-2 text-right">失效冻结</th>
                      <th class="px-3 py-2 text-right">平均号龄(天)</th>
                      <th class="px-3 py-2 text-right">存活率</th>
                    </tr>
                  </thead>
                  <tbody class="divide-y divide-[var(--line-subtle)]">
                    <tr v-if="riskReport.tag_survival_risk.length === 0">
                      <td colspan="7" class="px-3 py-6 text-center text-[var(--muted)]">暂无账号数据</td>
                    </tr>
                    <tr
                      v-for="row in riskReport.tag_survival_risk"
                      :key="row.tag"
                      class="hover:bg-[var(--surface-hover)]"
                    >
                      <td class="px-3 py-2 font-medium text-[var(--ink)]">
                        <button
                          type="button"
                          class="inline-flex cursor-pointer items-center gap-1 text-left hover:text-[var(--accent)] hover:underline"
                          title="点击钻取到账号列表筛选该标签号段（按健康分从低到高排列）"
                          @click="drillTagFromRiskReport(row.tag)"
                        >
                          <span>#{{ row.tag }}</span>
                          <ArrowUpRight class="h-3 w-3 opacity-65" />
                        </button>
                      </td>
                      <td class="px-3 py-2 text-right tabular-nums">{{ row.total_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-emerald-600 dark:text-emerald-400">{{ row.healthy_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-amber-600 dark:text-amber-400">{{ row.restricted_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-rose-600 dark:text-rose-400">{{ row.dead_accounts }}</td>
                      <td class="px-3 py-2 text-right tabular-nums text-[var(--muted)]">{{ row.avg_age_days }}</td>
                      <td class="px-3 py-2 text-right tabular-nums">
                        <span
                          class="badge"
                          :class="row.survival_rate_pct < 60 ? 'badge-red' : row.survival_rate_pct < 85 ? 'badge-amber' : 'badge-green'"
                        >
                          {{ row.survival_rate_pct }}%
                        </span>
                      </td>
                    </tr>
                  </tbody>
                </table>
              </div>
            </div>
          </template>
        </div>

        <div class="flex items-center justify-between border-t border-[var(--line-subtle)] bg-[var(--surface-alt)]/45 px-5 py-3 text-[11px] text-[var(--muted)]">
          <span>{{ riskReport ? `统计快照生成于 ${riskReport.generated_at}` : '' }}</span>
          <button type="button" class="btn btn-sm" @click="closeRiskModal">关闭</button>
        </div>
      </div>
    </div>

    <!-- 全站多维一键运维健康体检报告弹窗 -->
    <div
      v-if="diagModalOpen"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="closeDiagnosticsModal"
    >
      <div class="modal-panel flex max-h-[85vh] w-full max-w-2xl flex-col overflow-hidden">
        <div class="flex items-start justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-4">
          <div>
            <h3 class="flex items-center gap-2 text-[15px] font-semibold text-[var(--ink)]">
              <ShieldCheck class="h-4.5 w-4.5 text-[var(--accent)]" />
              <span>系统 {{ diagReport ? diagReport.checks.length : 10 }} 维运维健康体检中心</span>
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              实时巡检控制台安全、账号存活、代理密度、Bot 矩阵、定时熔断、AI 引擎、Webhook、自动备份、角色健康与运营盲区
            </p>
          </div>
          <div class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :disabled="diagLoading"
              @click="openDiagnosticsModal"
            >
              {{ diagLoading ? '巡检中…' : '重新体检' }}
            </button>
            <button type="button" class="btn btn-ghost btn-xs" @click="closeDiagnosticsModal">
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <div class="flex-1 space-y-3.5 overflow-y-auto px-5 py-4 text-xs">
          <div v-if="diagLoading && !diagReport" class="py-12 text-center text-[var(--muted)]">
            正在扫描系统全链路运行健康状态…
          </div>
          <template v-else-if="diagReport">
            <div class="flex flex-wrap items-center justify-between gap-3 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-3">
              <div class="flex items-center gap-3">
                <div
                  class="flex h-12 w-12 items-center justify-center rounded-full text-lg font-bold tabular-nums"
                  :class="
                    diagReport.overall === 'healthy'
                      ? 'bg-emerald-100 text-emerald-700 dark:bg-emerald-500/20 dark:text-emerald-300'
                      : diagReport.overall === 'degraded'
                        ? 'bg-amber-100 text-amber-700 dark:bg-amber-500/20 dark:text-amber-300'
                        : 'bg-rose-100 text-rose-700 dark:bg-rose-500/20 dark:text-rose-300'
                  "
                >
                  {{ diagReport.score }}
                </div>
                <div>
                  <div class="text-[13.5px] font-semibold text-[var(--ink)]">
                    {{
                      diagReport.overall === 'healthy'
                        ? '系统整体运行健康'
                        : diagReport.overall === 'degraded'
                          ? '存在待优化预警项'
                          : '发现高危运维风险，建议立即处理'
                    }}
                  </div>
                  <div class="mt-0.5 text-[11px] tabular-nums text-[var(--muted)]">
                    巡检时间：{{ diagReport.checked_at }} · 正常 {{ diagReport.ok_count }} / 预警 {{ diagReport.warn_count }} / 严重 {{ diagReport.error_count }}
                  </div>
                </div>
              </div>
              <span
                class="badge"
                :class="
                  diagReport.overall === 'healthy'
                    ? 'badge-green'
                    : diagReport.overall === 'degraded'
                      ? 'badge-amber'
                      : 'badge-red'
                "
              >
                健康分 {{ diagReport.score }} / 100
              </span>
            </div>

            <div class="space-y-2">
              <div
                v-for="item in diagReport.checks"
                :key="item.key"
                class="flex flex-wrap items-start justify-between gap-3 rounded-[8px] border border-[var(--line-subtle)] p-3"
                :class="
                  item.level === 'error'
                    ? 'bg-rose-50/60 dark:bg-rose-500/10'
                    : item.level === 'warn'
                      ? 'bg-amber-50/50 dark:bg-amber-500/10'
                      : 'bg-[var(--surface)]'
                "
              >
                <div class="min-w-0 flex-1 space-y-1">
                  <div class="flex flex-wrap items-center gap-2">
                    <span
                      class="badge !py-0 !text-[10px]"
                      :class="
                        item.level === 'ok'
                          ? 'badge-green'
                          : item.level === 'warn'
                            ? 'badge-amber'
                            : 'badge-red'
                      "
                    >
                      {{ item.level === 'ok' ? '正常' : item.level === 'warn' ? '预警' : '高危' }}
                    </span>
                    <span class="font-semibold text-[var(--ink)]">{{ item.title }}</span>
                  </div>
                  <div class="text-[12px] text-[var(--ink-secondary)]">{{ item.summary }}</div>
                  <div class="text-[11px] text-[var(--muted)]">建议：{{ item.suggestion }}</div>
                </div>
                <button
                  v-if="item.action_tab"
                  type="button"
                  class="btn btn-xs shrink-0"
                  :class="item.level === 'error' ? 'btn-danger' : item.level === 'warn' ? 'btn-primary' : ''"
                  @click="jumpFromDiagnostic(item.action_tab, item.key, item.level, item.action_label)"
                >
                  {{ item.action_label || '前往处理' }}
                  <ArrowUpRight class="h-3 w-3" />
                </button>
              </div>
            </div>
          </template>
        </div>
      </div>
    </div>
  </div>
</template>
