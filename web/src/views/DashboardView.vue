<script setup lang="ts">
/**
 * TG-Hub 运营驾驶舱视图（非对称 Bento + Double-Bezel 精工布局）。
 *
 * 汇总账号矩阵健康度、运行中/可恢复任务、CRM 线索漏斗、持久化代理资产池、
 * 7/14/30 日趋势柱图、操作分类统计、标签分组健康度与智能死群诊断。
 */
import { computed, ref } from 'vue'
import {
  Activity,
  AlertTriangle,
  ArrowUpRight,
  Bell,
  Bot,
  Crosshair,
  Flame,
  History,
  Inbox,
  LogOut,
  Radio,
  Repeat,
  Send,
  Settings,
  ShieldAlert,
  Shuffle,
  Sparkles,
  Trash2,
  TrendingUp,
  UserCheck,
  UserPlus,
  Users,
} from 'lucide-vue-next'
import { api, computeAccountHealthScore, statusBadgeClass, taskKindName } from '../api/client'
import {
  askConfirm,
  refreshAll,
  refreshDashboard,
  refreshPresets,
  store,
  toast,
  type AccountsPresetFilter,
  type GroupDirPresetFilter,
  type LeadsPresetFilter,
  type LogsPresetFilter,
} from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const switchingDays = ref(false)
const cleaningDeadGroups = ref(false)
const leavingDeadGroups = ref(false)
const rebalancingProxies = ref(false)

const runningTasks = computed(() =>
  store.tasks.filter((t) => ['执行中', '正在停止'].includes(t.status)),
)
const recentTasks = computed(() => store.tasks.slice(0, 6))
const dailyStats = computed(() => store.dashboard?.daily_stats || [])
const accountStats = computed(() => store.dashboard?.account_stats || [])
const opBreakdown = computed(() => store.dashboard?.op_breakdown || [])
const tagHealth = computed(() => store.dashboard?.tag_health || [])
const deadGroups = computed(() => store.dashboard?.dead_groups || [])
const leadFunnel = computed(() => store.dashboard?.lead_funnel || null)
const dueFollowUps = computed(() => store.dashboard?.due_follow_ups || 0)
const proxyPoolSummary = computed(() => store.dashboard?.proxy_pool_summary || null)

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

function drillLogs(filter: LogsPresetFilter) {
  if (isSupportRole.value) return
  store.logsPresetFilter = filter
  emit('navigate', 'logs')
}

function drillGroupDirectory(filter: GroupDirPresetFilter) {
  if (isSupportRole.value) return
  store.groupDirPresetFilter = filter
  emit('navigate', 'group_directory')
}

function drillLeads(filter: LeadsPresetFilter) {
  if (isSupportRole.value) return
  store.leadsPresetFilter = filter
  emit('navigate', 'leads')
}

function drillAutoReplyRule(ruleName: string) {
  store.autoReplyOpenTab = 'rules'
  store.autoReplyPresetSearch = ruleName
  emit('navigate', 'auto_reply')
}
const todayQuotas = computed(() => store.dashboard?.today_quotas || [])
const proxyOverloads = computed(() => store.dashboard?.proxy_overloads || [])
const sourceRoi = computed(() => store.dashboard?.source_roi || [])
const variantRoi = computed(() => store.dashboard?.variant_roi || [])
const operatorWorkload = computed(() => store.dashboard?.operator_workload || [])
const failureReasons = computed(() => store.dashboard?.failure_reasons || [])
const topAutoReplyRules = computed(() => store.dashboard?.top_auto_reply_rules || [])
const warmupSummary = computed(() => store.dashboard?.warmup_summary || null)
const maxRuleHits = computed(() =>
  Math.max(1, ...topAutoReplyRules.value.map((r) => r.hit_count || 0)),
)
const todayQuotaTotals = computed(() => {
  let direct = 0
  let broadcast = 0
  let joins = 0
  let invites = 0
  for (const q of todayQuotas.value) {
    direct += q.direct_sent
    broadcast += q.broadcast_sent
    joins += q.group_joins
    invites += q.group_invites || 0
  }
  return { direct, broadcast, joins, invites, total: direct + broadcast + joins + invites }
})

const avgAccountHealth = computed(() => {
  if (store.accounts.length === 0) return null
  const density = new Map<string, number>()
  for (const a of store.accounts) {
    if (a.connection.mode === 'proxy' && a.connection.addr) {
      const k = `${a.connection.proxy_type}://${a.connection.addr.toLowerCase()}:${a.connection.port}`
      density.set(k, (density.get(k) || 0) + 1)
    }
  }
  const qMap = new Map(todayQuotas.value.map((q) => [q.account_id, q]))
  let sum = 0
  for (const a of store.accounts) {
    const k =
      a.connection.mode === 'proxy' && a.connection.addr
        ? `${a.connection.proxy_type}://${a.connection.addr.toLowerCase()}:${a.connection.port}`
        : ''
    sum += computeAccountHealthScore(a, k ? density.get(k) || 0 : 0, qMap.get(a.id)).score
  }
  return Math.round(sum / store.accounts.length)
})

function quotaMaxRatio(q: {
  direct_sent: number
  broadcast_sent: number
  group_joins: number
  group_invites?: number
  direct_limit?: number
  broadcast_limit?: number
  join_limit?: number
  invite_limit?: number
}): number {
  const ratios: number[] = []
  if (q.direct_limit && q.direct_limit > 0) ratios.push(q.direct_sent / q.direct_limit)
  if (q.broadcast_limit && q.broadcast_limit > 0) ratios.push(q.broadcast_sent / q.broadcast_limit)
  if (q.join_limit && q.join_limit > 0) ratios.push(q.group_joins / q.join_limit)
  if (q.invite_limit && q.invite_limit > 0) ratios.push((q.group_invites || 0) / q.invite_limit)
  if (ratios.length === 0) return 0
  return Math.min(100, Math.round(Math.max(...ratios) * 100))
}

function quotaBarColor(pct: number): string {
  if (pct >= 100) return 'bg-rose-500'
  if (pct >= 80) return 'bg-amber-500'
  return 'bg-[var(--accent)]'
}
const currentDays = computed(() => store.dashboard?.days || store.dashboardDays || 7)

const maxDailyTotal = computed(() =>
  Math.max(1, ...dailyStats.value.map((d) => d.total)),
)
const rangeTotal = computed(() =>
  dailyStats.value.reduce((acc, d) => acc + d.total, 0),
)
const rangeSucceeded = computed(() =>
  dailyStats.value.reduce((acc, d) => acc + d.succeeded, 0),
)
const rangeRate = computed(() =>
  rangeTotal.value > 0
    ? Math.round((rangeSucceeded.value / rangeTotal.value) * 100)
    : 0,
)
const deadGroupsInPresetsCount = computed(() =>
  deadGroups.value.filter((g) => g.in_presets > 0).length,
)

async function selectDays(d: 7 | 14 | 30) {
  if (switchingDays.value || currentDays.value === d) return
  switchingDays.value = true
  try {
    await refreshDashboard(d)
  } finally {
    switchingDays.value = false
  }
}

async function cleanAllDeadGroups() {
  if (cleaningDeadGroups.value) return
  const targets = deadGroups.value.filter((g) => g.in_presets > 0)
  if (targets.length === 0) {
    toast('当前没有存在于目标预设中的死群需要清理', 'info')
    return
  }
  const ok = await askConfirm({
    title: '一键清理目标预设中的死群',
    message: `将从全部已保存的目标群组预设中移除 ${targets.length} 个连续群发失败的死群（仅修改预设，不执行退群）。确认继续？`,
    confirmText: '确认清理',
    danger: true,
  })
  if (!ok) return
  cleaningDeadGroups.value = true
  try {
    const group_ids = targets.map((g) => g.group_id).filter((id): id is number => id !== null)
    const group_titles = targets.map((g) => g.group_title).filter(Boolean)
    const res = await api.cleanDeadGroupsFromPresets({ group_ids, group_titles })
    const deletedHint =
      res.deleted_presets && res.deleted_presets > 0
        ? `（并自动删除 ${res.deleted_presets} 套已空预设）`
        : ''
    toast(`已清理 ${res.updated_presets} 套预设中共 ${res.removed_targets} 条死群目标${deletedHint}`, 'success')
    await Promise.all([refreshPresets(), refreshDashboard()])
  } catch (e: any) {
    toast(e.message || '清理失败', 'error')
  } finally {
    cleaningDeadGroups.value = false
  }
}

async function leaveAllDeadGroups() {
  if (leavingDeadGroups.value || deadGroups.value.length === 0) return
  const ok = await askConfirm({
    title: '一键发起退出死群任务',
    message: `将根据各账号本地已加群缓存与目标预设，自动找出持有这 ${deadGroups.value.length} 个连续失败死群的健康账号并启动批量退群任务（自动跳过群主保护）。\n\n退出后不可自动撤回，确认继续？`,
    confirmText: '立即退死群',
    danger: true,
  })
  if (!ok) return
  leavingDeadGroups.value = true
  try {
    const group_ids = deadGroups.value
      .map((g) => g.group_id)
      .filter((id): id is number => id !== null)
    const group_titles = deadGroups.value.map((g) => g.group_title).filter(Boolean)
    const res = await api.leaveDeadGroups({ group_ids, group_titles, interval: 5, interval_max: 12 })
    toast(
      `已启动死群退群任务（共 ${res.target_count} 个目标${res.skipped_creators > 0 ? `，保护跳过群主 ${res.skipped_creators} 个` : ''}）`,
      'success',
    )
    store.detailTaskId = res.task.id
  } catch (e: any) {
    toast(e.message || '发起退死群失败', 'error')
  } finally {
    leavingDeadGroups.value = false
  }
}

async function rebalanceOverloadedProxies() {
  if (rebalancingProxies.value || proxyOverloads.value.length === 0) return
  const ok = await askConfirm({
    title: '一键均衡分流过载代理节点',
    message: `当前有 ${proxyOverloads.value.length} 个代理出口挂载 ≥ 4 个账号。系统将把独立代理节点的超额账号（保留每节点 ≤ 3 号）自动迁往代理池内负载最轻且测速健康的空闲节点，并重置对应长连接。确认执行？`,
    confirmText: '立即均衡分流',
  })
  if (!ok) return
  rebalancingProxies.value = true
  try {
    const res = await api.rebalanceOverloadedProxies(3)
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
    toast(e.message || '代理均衡分流失败', 'error')
  } finally {
    rebalancingProxies.value = false
  }
}

const allWorkflows = [
  {
    key: 'history',
    icon: Inbox,
    title: '聚合收件箱',
    desc: '跨账号自动巡检、桌面提醒音、777000 验证码识别、多语翻译与 AI 拟稿回复',
    action: '进入客服台',
    roles: ['admin', 'operator', 'support'],
  },
  {
    key: 'auto_reply',
    icon: Bot,
    title: 'AI 智能自动回复',
    desc: '读取对话上下文自动拟人应答，故障自动降级静态话术，支持值守窗口与告警',
    action: '管理规则',
    roles: ['admin', 'operator', 'support'],
  },
  {
    key: 'accounts',
    icon: Users,
    title: '账号资产与扫码登录',
    desc: '协议号 / tdata / 原生二维码扫码、标签分组、持久化代理池与批量安全加固',
    action: '管理矩阵',
    roles: ['admin', 'operator'],
  },
  {
    key: 'warmup',
    icon: Flame,
    title: '自动化养号与 P2P 互聊',
    desc: '频道阅读、概率点赞、池内账号两两模拟对话与每日定时保活',
    action: '启动养号',
    roles: ['admin', 'operator'],
  },
  {
    key: 'broadcast',
    icon: Send,
    title: '多轮群发与 AI 防重变体',
    desc: '纯文/多图/视频PDF/转发轮播，支持收藏夹试投预览与 AI 扩写防重文案',
    action: '新建群发',
    roles: ['admin', 'operator'],
  },
  {
    key: 'channel_relay',
    icon: Repeat,
    title: '7×24 频道搬运与 AI 洗稿',
    desc: '监听源频道/源群自动搬运（支持相册组与跨号媒体）、关键词清洗与大模型洗稿翻译',
    action: '配置搬运',
    roles: ['admin', 'operator'],
  },
  {
    key: 'leads',
    icon: Crosshair,
    title: '线索采集与 CRM 漏斗',
    desc: '多群活跃成员采集 + 外部名单解析导入，一站式漏斗跟进与带入私发',
    action: '进入 CRM',
    roles: ['admin', 'operator'],
  },
  {
    key: 'direct_keyword',
    icon: Radio,
    title: '关键词监听与线索捕获',
    desc: '实时捕获群内高意向发言者，支持纯入池不骚扰或自动入队私信触达',
    action: '配置监听',
    roles: ['admin', 'operator'],
  },
]

const workflows = computed(() => allWorkflows.filter((w) => w.roles.includes(store.role)))
const isSupportRole = computed(() => store.role === 'support')
</script>

<template>
  <div class="space-y-3.5">
    <!-- 到期客服回访提醒预警条（点击直达聚合收件箱「待回访」队列） -->
    <div
      v-if="dueFollowUps > 0"
      class="flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-amber-300/70 bg-amber-500/[0.08] px-4 py-2.5 text-xs text-amber-900 dark:border-amber-400/35 dark:bg-amber-500/10 dark:text-amber-200"
    >
      <div class="flex items-center gap-2.5">
        <span class="flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-amber-500/15 text-amber-600 dark:text-amber-300">
          <Bell class="h-3.5 w-3.5" />
        </span>
        <div>
          <span class="font-semibold">当前有 {{ dueFollowUps }} 条预约客户回访已到期</span>
          <span class="ml-2 text-[11px] opacity-85">后台每分钟自动巡检并通过告警通道提醒，建议立即优先处理</span>
        </div>
      </div>
      <button
        type="button"
        class="btn btn-sm !border-amber-400/60 !bg-amber-500 !text-white hover:!bg-amber-600"
        @click="openDueFollowUps"
      >
        <Inbox class="h-3.5 w-3.5" />
        立即处理待回访
      </button>
    </div>

    <!-- Band 1: Double-Bezel 非对称驾驶舱 Hero（6 / 3 / 3，避免窄屏卡片文字折行） -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <!-- 6 列：主控简报与核心入口 -->
      <div class="bezel-outer lg:col-span-6">
        <div
          class="bezel-inner relative flex min-h-[214px] flex-col justify-between overflow-hidden p-6 sm:p-7"
        >
          <div
            class="pointer-events-none absolute -right-16 -top-16 h-52 w-52 rounded-full opacity-55 blur-3xl"
            style="background: radial-gradient(circle, var(--accent-soft) 0%, transparent 72%)"
          ></div>
          <div class="relative max-w-xl">
            <div class="mb-2 inline-flex items-center gap-1.5 text-[11px] font-semibold tracking-[0.04em] text-[var(--accent)]">
              <Sparkles class="h-3.5 w-3.5" />
              <span>{{ isSupportRole ? 'PRIVATE DESK · 私域客服中心' : 'OPERATIONS COCKPIT · 多号调度中枢' }}</span>
            </div>
            <h2 class="text-balance text-[25px] font-bold leading-[1.12] tracking-[-0.03em] text-[var(--ink)] sm:text-[29px]">
              {{ isSupportRole ? '全号私域响应与 AI 客服台' : 'Telegram 矩阵运营与自动化中台' }}
            </h2>
            <p class="mt-2 text-pretty text-[13px] leading-relaxed text-[var(--muted)]">
              Rust 异步核心与双引擎持久化存储，覆盖原生扫码与协议号接入、AI 拟人客服、链接预检定时加群、多号并发群发与全链路 CRM 漏斗。
            </p>
          </div>

          <div class="relative mt-5 flex flex-wrap items-center gap-2">
            <template v-if="isSupportRole">
              <button
                type="button"
                class="btn btn-primary group !rounded-full !py-1.5 !pl-4 !pr-1.5"
                @click="emit('navigate', 'history')"
              >
                <Inbox class="h-3.5 w-3.5" />
                <span>打开聚合收件箱</span>
                <span class="ml-1 inline-flex h-6 w-6 items-center justify-center rounded-full bg-white/15 transition-transform group-hover:translate-x-0.5 group-hover:-translate-y-0.5 dark:bg-black/15">
                  <ArrowUpRight class="h-3.5 w-3.5" />
                </span>
              </button>
              <button type="button" class="btn !rounded-full" @click="emit('navigate', 'auto_reply')">
                <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
                AI 自动回复
              </button>
              <button type="button" class="btn !rounded-full" @click="emit('navigate', 'settings')">
                <Settings class="h-3.5 w-3.5" />
                个人密码
              </button>
            </template>
            <template v-else>
              <button
                type="button"
                class="btn btn-primary group !rounded-full !py-1.5 !pl-4 !pr-1.5"
                @click="emit('navigate', 'accounts')"
              >
                <UserPlus class="h-3.5 w-3.5" />
                <span>导入 / 扫码接入账号</span>
                <span class="ml-1 inline-flex h-6 w-6 items-center justify-center rounded-full bg-white/15 transition-transform group-hover:translate-x-0.5 group-hover:-translate-y-0.5 dark:bg-black/15">
                  <ArrowUpRight class="h-3.5 w-3.5" />
                </span>
              </button>
              <button type="button" class="btn !rounded-full" @click="emit('navigate', 'history')">
                <Inbox class="h-3.5 w-3.5 text-[var(--accent)]" />
                聚合收件箱
              </button>
              <button type="button" class="btn !rounded-full" @click="emit('navigate', 'tasks')">
                <History class="h-3.5 w-3.5" />
                定时与断点恢复
              </button>
            </template>
          </div>
        </div>
      </div>

      <!-- 3 列：碳黑高对比账号总量卡 -->
      <div class="bezel-outer lg:col-span-3">
        <button
          type="button"
          class="group flex h-full min-h-[190px] w-full cursor-pointer flex-col justify-between rounded-[13px] bg-[#161715] p-5 text-left text-[#f5f4ef] transition-all duration-200 hover:bg-[#1e201d] dark:bg-[#191d23] dark:hover:bg-[#20252d] sm:p-6 lg:min-h-[214px]"
          @click="emit('navigate', isSupportRole ? 'history' : 'accounts')"
        >
          <div class="flex w-full items-center justify-between gap-2">
            <span class="whitespace-nowrap text-[12.5px] font-medium text-white/65">已接入账号矩阵</span>
            <span class="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-white/10 transition-transform duration-200 group-hover:translate-x-0.5 group-hover:-translate-y-0.5">
              <ArrowUpRight class="h-3.5 w-3.5" />
            </span>
          </div>
          <div>
            <div class="tabular-nums text-[52px] font-bold leading-none tracking-[-0.04em]">
              {{ store.dashboard?.accounts_total ?? 0 }}
            </div>
            <div class="mt-3 flex flex-wrap items-center gap-2 whitespace-nowrap text-[12px] text-white/75 tabular-nums">
              <span class="inline-flex items-center gap-1">
                <span class="h-1.5 w-1.5 rounded-full bg-emerald-400"></span>
                可用 {{ store.dashboard?.accounts_valid ?? 0 }}
              </span>
              <span class="text-white/30">·</span>
              <span
                :class="!isSupportRole && (store.dashboard?.accounts_restricted ?? 0) > 0 ? 'underline decoration-white/40 underline-offset-2 hover:text-amber-300' : ''"
                :title="!isSupportRole ? '点击直达查看受限账号列表' : ''"
                @click.stop="!isSupportRole && (store.dashboard?.accounts_restricted ?? 0) > 0 && drillAccounts({ status: 'restricted' })"
              >
                受限 {{ store.dashboard?.accounts_restricted ?? 0 }}
              </span>
              <template v-if="(store.dashboard?.accounts_invalid ?? 0) > 0">
                <span class="text-white/30">·</span>
                <span
                  class="text-rose-300"
                  :class="!isSupportRole ? 'underline decoration-rose-300/40 underline-offset-2 hover:text-rose-200' : ''"
                  :title="!isSupportRole ? '点击直达排查登录失效与疑似冻结账号' : ''"
                  @click.stop="!isSupportRole && drillAccounts({ status: 'invalid' })"
                >
                  异常 {{ store.dashboard?.accounts_invalid
                  }}<template v-if="(store.dashboard?.accounts_frozen ?? 0) > 0">（冻 {{ store.dashboard?.accounts_frozen }}）</template>
                </span>
              </template>
              <template v-if="avgAccountHealth !== null">
                <span class="text-white/30">·</span>
                <span
                  class="text-emerald-300"
                  :class="!isSupportRole ? 'underline decoration-emerald-300/40 underline-offset-2 hover:text-emerald-200' : ''"
                  :title="!isSupportRole ? '点击按健康分从低到高排查风险账号' : ''"
                  @click.stop="
                    !isSupportRole &&
                      drillAccounts({
                        status: avgAccountHealth < 70 ? 'low_health' : 'all',
                        sortBy: 'health_asc',
                      })
                  "
                >
                  均分 {{ avgAccountHealth }}
                </span>
              </template>
            </div>
          </div>
        </button>
      </div>

      <!-- 3 列：翡翠主色快捷调度卡 -->
      <div class="bezel-outer lg:col-span-3">
        <button
          type="button"
          class="group flex h-full min-h-[190px] w-full cursor-pointer flex-col justify-between rounded-[13px] p-5 text-left text-white transition-all duration-200 hover:brightness-105 sm:p-6 lg:min-h-[214px]"
          style="background: linear-gradient(150deg, #0f947a 0%, #096553 100%)"
          @click="emit('navigate', isSupportRole ? 'auto_reply' : 'broadcast')"
        >
          <div class="flex w-full items-center justify-between gap-2">
            <span class="whitespace-nowrap text-[12.5px] font-medium text-white/80">{{ isSupportRole ? 'AI 客服' : '快速调度' }}</span>
            <span class="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-white/15 transition-transform duration-200 group-hover:translate-x-0.5 group-hover:-translate-y-0.5">
              <ArrowUpRight class="h-3.5 w-3.5" />
            </span>
          </div>
          <div>
            <div class="whitespace-nowrap text-[22px] font-bold leading-tight tracking-[-0.025em]">
              {{ isSupportRole ? '自动回复' : '新建群发' }}
            </div>
            <div class="mt-2 whitespace-nowrap tabular-nums text-[12px] text-white/85">
              当前运行 {{ runningTasks.length }} 项
            </div>
          </div>
        </button>
      </div>
    </section>

    <!-- Band 2: 4 列关键遥测指标 + 运行环境状态 -->
    <section class="grid grid-cols-1 gap-3.5 sm:grid-cols-2 lg:grid-cols-12">
      <button
        type="button"
        class="card-interactive flex flex-col justify-between p-5 text-left lg:col-span-3"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
      >
        <div class="flex items-center justify-between">
          <span class="text-[12px] font-medium text-[var(--muted)]">运行中任务</span>
          <span
            class="h-2 w-2 rounded-full"
            :class="runningTasks.length > 0 ? 'animate-pulse bg-[var(--accent)]' : 'bg-[var(--line)]'"
          ></span>
        </div>
        <div class="mt-4">
          <div class="tabular-nums text-[38px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ runningTasks.length }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            累计创建 {{ store.dashboard?.tasks_total ?? 0 }} 个任务
          </div>
        </div>
      </button>

      <button
        type="button"
        class="card-interactive flex flex-col justify-between p-5 text-left lg:col-span-3"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
      >
        <span class="text-[12px] font-medium text-[var(--muted)]">待恢复断点</span>
        <div class="mt-4">
          <div class="tabular-nums text-[38px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ store.dashboard?.tasks_recoverable ?? 0 }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            已停止或中断 · 支持一键续跑
          </div>
        </div>
      </button>

      <button
        type="button"
        class="card-interactive flex flex-col justify-between p-5 text-left lg:col-span-3"
        @click="emit('navigate', isSupportRole ? 'history' : 'direct_watch')"
      >
        <span class="text-[12px] font-medium text-[var(--muted)]">私信去重账本</span>
        <div class="mt-4">
          <div class="tabular-nums text-[38px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ store.dedup.sent }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            已确认送达 · 待确认 {{ store.dedup.pending }}
          </div>
        </div>
      </button>

      <div
        class="card flex flex-col justify-between p-5 lg:col-span-3"
      >
        <div class="flex items-center justify-between">
          <span class="text-[12px] font-semibold text-[var(--ink)]">服务端运行环境</span>
          <span class="badge badge-gray mono !text-[10.5px]">
            v{{ store.dashboard?.version || '0.5.0' }}
          </span>
        </div>
        <div class="mt-3.5 space-y-1.5 text-[12px]">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[var(--muted)]">全局网络</span>
            <span class="truncate font-medium text-[var(--ink)]">
              {{
                store.settings?.proxy_mode === 'proxy'
                  ? `${store.settings.proxy_type.toUpperCase()} · ${store.settings.proxy_host}:${store.settings.proxy_port}`
                  : '直连模式'
              }}
            </span>
          </div>
          <div class="flex items-center justify-between gap-2">
            <span class="text-[var(--muted)]">存储引擎</span>
            <span class="truncate font-medium text-[var(--ink)]" :title="store.dashboard?.db_label || 'SQLite'">
              {{ store.dashboard?.db_backend === 'mysql' ? 'MySQL' : 'SQLite（内置）' }}
            </span>
          </div>
          <div class="flex items-center justify-between gap-3">
            <span class="shrink-0 text-[var(--muted)]">数据卷</span>
            <code class="mono truncate text-[11px] text-[var(--ink-secondary)]" :title="store.dashboard?.data_dir || '/data'">
              {{ store.dashboard?.data_dir || '/data' }}
            </code>
          </div>
          <div class="flex items-center justify-between gap-2">
            <span class="text-[var(--muted)]">话术 / 定时</span>
            <span class="tabular-nums font-medium text-[var(--ink)]">
              {{ store.templates.length }} 套 · {{ store.dashboard?.schedules_active ?? 0 }} 计划
            </span>
          </div>
        </div>
      </div>
    </section>

    <!-- Band 2.5: CRM 转化漏斗 & 代理资产池全景 -->
    <section
      v-if="!isSupportRole && (leadFunnel || proxyPoolSummary)"
      class="grid grid-cols-1 gap-3.5 lg:grid-cols-12"
    >
      <button
        v-if="leadFunnel"
        type="button"
        class="card-interactive flex flex-wrap items-center justify-between gap-4 p-5 text-left lg:col-span-7"
        title="点击直达本地 CRM 转化线索池"
        @click="drillLeads({ tab: 'pool' })"
      >
        <div>
          <div class="flex items-center gap-2">
            <span class="text-[13.5px] font-semibold text-[var(--ink)]">线索池 CRM 转化漏斗</span>
            <span class="badge badge-blue tabular-nums">共 {{ leadFunnel.total }} 条线索</span>
          </div>
          <div class="mt-2.5 flex flex-wrap items-center gap-3.5 text-xs text-[var(--muted)] tabular-nums">
            <span>待触达 <strong class="text-[var(--ink)]">{{ leadFunnel.new_count }}</strong></span>
            <span>已私信 <strong class="text-[var(--ink)]">{{ leadFunnel.contacted }}</strong></span>
            <span>已回复 <strong class="text-[var(--accent)]">{{ leadFunnel.replied }}</strong></span>
            <span>已转化 <strong class="text-emerald-600 dark:text-emerald-400">{{ leadFunnel.converted }}</strong></span>
          </div>
        </div>
        <div class="flex items-center gap-5 text-right tabular-nums">
          <div>
            <div class="text-[10.5px] text-[var(--muted)]">回复率</div>
            <div class="text-[20px] font-bold tracking-[-0.02em] text-[var(--ink)]">
              {{ leadFunnel.reply_rate_pct.toFixed(1) }}%
            </div>
          </div>
          <div>
            <div class="text-[10.5px] text-[var(--muted)]">转化率</div>
            <div class="text-[20px] font-bold tracking-[-0.02em] text-[var(--accent)]">
              {{ leadFunnel.conversion_rate_pct.toFixed(1) }}%
            </div>
          </div>
          <ArrowUpRight class="h-4 w-4 text-[var(--muted)]" />
        </div>
      </button>

      <button
        v-if="proxyPoolSummary"
        type="button"
        class="card-interactive flex flex-wrap items-center justify-between gap-4 p-5 text-left lg:col-span-5"
        :class="proxyPoolSummary.failed > 0 ? '!border-rose-400/50' : ''"
        title="点击直达打开持久化代理资产池管理弹窗"
        @click="drillAccounts({ openProxyPool: true })"
      >
        <div>
          <div class="flex items-center gap-2">
            <span class="text-[13.5px] font-semibold text-[var(--ink)]">持久化代理资产池</span>
            <span v-if="proxyPoolSummary.failed > 0" class="badge badge-red tabular-nums">
              {{ proxyPoolSummary.failed }} 节点失效
            </span>
            <span v-else class="badge badge-green tabular-nums">
              {{ proxyPoolSummary.total > 0 ? '全部健康' : '待导入节点' }}
            </span>
          </div>
          <div class="mt-2.5 flex flex-wrap items-center gap-3.5 text-xs text-[var(--muted)] tabular-nums">
            <span>总计 <strong class="text-[var(--ink)]">{{ proxyPoolSummary.total }}</strong></span>
            <span>健康 <strong class="text-emerald-600 dark:text-emerald-400">{{ proxyPoolSummary.ok }}</strong></span>
            <span>失效 <strong class="text-rose-600 dark:text-rose-400">{{ proxyPoolSummary.failed }}</strong></span>
            <span>待测 <strong class="text-[var(--ink)]">{{ proxyPoolSummary.untested }}</strong></span>
          </div>
        </div>
        <ArrowUpRight class="h-4 w-4 shrink-0 text-[var(--muted)]" />
      </button>
    </section>

    <!-- Band 2.75: 同 IP 代理高密度关联预警（当单代理绑定 >= 4 个账号时自动浮出） -->
    <section
      v-if="!isSupportRole && proxyOverloads.length > 0"
      class="card border-rose-300/65 bg-rose-50/55 p-4 dark:border-rose-500/35 dark:bg-rose-500/10"
    >
      <div class="flex flex-wrap items-center justify-between gap-2.5">
        <div class="flex items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-rose-600 dark:text-rose-400" />
          <span class="text-[13.5px] font-bold text-rose-800 dark:text-rose-200">
            同 IP 代理高密度关联预警（{{ proxyOverloads.length }} 个节点超载）
          </span>
          <span class="text-xs text-rose-700/85 dark:text-rose-200/80">
            单个代理出口挂载 ≥ 4 个账号存在连坐封控风险，建议拆分独立代理节点
          </span>
        </div>
        <div class="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            class="btn btn-xs !border-rose-400/60 !bg-rose-600 !text-white hover:!bg-rose-700"
            :disabled="rebalancingProxies"
            title="将超载代理出口的多余账号自动迁往代理池内负载最轻的健康空闲节点"
            @click="rebalanceOverloadedProxies"
          >
            <Shuffle class="h-3 w-3" />
            {{ rebalancingProxies ? '均衡分流中…' : '一键均衡分流' }}
          </button>
          <button
            type="button"
            class="btn btn-xs"
            @click="drillAccounts({ openProxyPool: true })"
          >
            打开代理资产池
          </button>
        </div>
      </div>
      <div class="mt-2.5 grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3">
        <button
          v-for="p in proxyOverloads.slice(0, 6)"
          :key="p.endpoint"
          type="button"
          class="cursor-pointer rounded-[9px] border border-rose-200/80 bg-[var(--surface)] px-3 py-2 text-left text-xs transition hover:border-rose-400 dark:border-rose-500/25 dark:hover:border-rose-400/60"
          :title="`点击直达筛选挂载在 ${p.endpoint} 上的全部账号进行分流`"
          @click="drillAccounts({ proxyHost: p.endpoint })"
        >
          <div class="flex items-center justify-between gap-2">
            <span class="mono truncate font-semibold text-[var(--ink)]" :title="p.endpoint">{{ p.endpoint }}</span>
            <span class="badge badge-red shrink-0 tabular-nums">{{ p.bound_accounts }} 个账号</span>
          </div>
          <div class="mt-1 truncate text-[11px] text-[var(--muted)]" :title="p.account_labels.join(' / ')">
            {{ p.account_labels.slice(0, 4).join(' · ') }}{{ p.account_labels.length > 4 ? ` 等 ${p.account_labels.length} 号` : '' }}
          </div>
        </button>
      </div>
    </section>

    <!-- Band 3: 12-Col 工作流直达栈 + 实时任务动态 -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <div class="card p-5 lg:col-span-7">
        <div class="mb-4 flex items-baseline justify-between">
          <h3 class="text-[15px] font-bold tracking-[-0.02em] text-[var(--ink)]">高频工作流直达</h3>
          <span class="text-[11.5px] text-[var(--muted)]">按业务阶段一键进入</span>
        </div>

        <div class="space-y-1.5">
          <button
            v-for="w in workflows"
            :key="w.key"
            type="button"
            class="group flex w-full cursor-pointer items-center justify-between gap-4 rounded-[11px] border border-transparent bg-[var(--surface-alt)] px-4 py-3 text-left transition-all duration-180 hover:border-[var(--accent-ring)] hover:bg-[var(--accent-soft)]"
            @click="emit('navigate', w.key)"
          >
            <div class="flex min-w-0 flex-1 items-center gap-3">
              <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] text-[var(--ink-secondary)] transition-colors group-hover:border-[var(--accent-ring)] group-hover:text-[var(--accent)]">
                <component :is="w.icon" class="h-4 w-4" />
              </div>
              <div class="min-w-0 flex-1 sm:flex sm:items-baseline sm:gap-3.5">
                <span class="block shrink-0 text-[13px] font-semibold text-[var(--ink)] sm:w-36">
                  {{ w.title }}
                </span>
                <span class="mt-0.5 block truncate text-[12px] text-[var(--muted)] sm:mt-0">
                  {{ w.desc }}
                </span>
              </div>
            </div>
            <div class="flex shrink-0 items-center gap-1 text-[12px] font-semibold text-[var(--muted)] transition-colors group-hover:text-[var(--accent)]">
              <span class="hidden sm:inline">{{ w.action }}</span>
              <ArrowUpRight class="h-3.5 w-3.5 transition-transform duration-180 group-hover:translate-x-0.5 group-hover:-translate-y-0.5" />
            </div>
          </button>
        </div>
      </div>

      <div class="card flex flex-col p-5 lg:col-span-5">
        <div class="mb-4 flex items-center justify-between">
          <h3 class="text-[15px] font-bold tracking-[-0.02em] text-[var(--ink)]">最近任务动态</h3>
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
          class="flex flex-1 flex-col items-start justify-between rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5"
        >
          <template v-if="isSupportRole">
            <div>
              <div class="text-[14px] font-semibold text-[var(--ink)]">暂无自动回复值守记录</div>
              <p class="mt-1.5 text-[12.5px] leading-relaxed text-[var(--muted)]">
                前往「聚合收件箱」统一接待各账号私域消息，或在「自动回复」启用 AI 拟人客服自动应答。
              </p>
            </div>
            <button type="button" class="btn btn-primary btn-sm mt-5" @click="emit('navigate', 'history')">
              进入聚合收件箱
            </button>
          </template>
          <template v-else>
            <div>
              <div class="text-[14px] font-semibold text-[var(--ink)]">尚无任务记录</div>
              <p class="mt-1.5 text-[12.5px] leading-relaxed text-[var(--muted)]">
                前往「账号管理」使用原生二维码扫码登录，或批量导入
                <code class="mono rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11.5px] text-[var(--ink)]">.session + .json</code>
                / <code class="mono rounded bg-[var(--surface)] px-1.5 py-0.5 text-[11.5px] text-[var(--ink)]">tdata.zip</code>
                ，即可开启自动化调度。
              </p>
            </div>
            <button type="button" class="btn btn-primary btn-sm mt-5" @click="emit('navigate', 'accounts')">
              立即接入账号
            </button>
          </template>
        </div>

        <div v-else class="space-y-2">
          <div
            v-for="t in recentTasks"
            :key="t.id"
            class="flex items-center justify-between gap-3 rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-3 transition-colors hover:bg-[var(--surface-hover)]"
          >
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span class="truncate text-[13px] font-semibold text-[var(--ink)]">{{ t.name }}</span>
                <span class="badge badge-gray !text-[10.5px]">{{ taskKindName(t.kind) }}</span>
              </div>
              <div class="mt-0.5 truncate text-[12px] text-[var(--muted)]">
                {{ t.summary }}
                <span v-if="t.countdown" class="tabular-nums font-semibold text-[var(--accent)]">
                  · {{ t.countdown }}
                </span>
              </div>
            </div>
            <div class="flex shrink-0 items-center gap-1.5">
              <span class="badge" :class="statusBadgeClass(t.status)">{{ t.status }}</span>
              <button type="button" class="btn btn-xs !bg-[var(--surface)]" @click="store.detailTaskId = t.id">
                明细
              </button>
            </div>
          </div>
        </div>
      </div>
    </section>

    <!-- Band 4: 7/14/30 天操作趋势与账号活跃榜单 -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <div class="card p-5 lg:col-span-7">
        <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-bold tracking-[-0.02em] text-[var(--ink)]">
              近 {{ currentDays }} 天操作与成功率趋势
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              共记录 <span class="tabular-nums font-semibold text-[var(--ink)]">{{ rangeTotal }}</span> 次操作，成功
              <span class="tabular-nums font-semibold text-[var(--accent)]">{{ rangeSucceeded }}</span> 次（成功率
              <span class="tabular-nums font-semibold text-[var(--ink)]">{{ rangeRate }}%</span>）
            </p>
          </div>
          <div class="flex items-center gap-2">
            <div class="segmented">
              <button
                v-for="d in ([7, 14, 30] as const)"
                :key="d"
                type="button"
                class="segmented-btn !px-2.5 !py-1 !text-[11px]"
                :class="{ 'segmented-btn-active': currentDays === d }"
                :disabled="switchingDays"
                @click="selectDays(d)"
              >
                {{ d }}天
              </button>
            </div>
            <button v-if="store.role !== 'support'" type="button" class="btn btn-xs" @click="emit('navigate', 'logs')">
              审计日志
            </button>
          </div>
        </div>

        <div
          class="grid h-44 items-end rounded-[12px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 pb-3 pt-4"
          :class="dailyStats.length > 14 ? 'gap-1' : 'gap-2.5'"
          :style="{ gridTemplateColumns: `repeat(${Math.max(1, dailyStats.length)}, minmax(0, 1fr))` }"
        >
          <div
            v-for="(d, idx) in dailyStats"
            :key="d.date"
            class="flex h-full flex-col items-center justify-end gap-1.5"
            :title="`${d.date}：总计 ${d.total}，成功 ${d.succeeded}，失败 ${d.failed}`"
          >
            <span
              v-if="dailyStats.length <= 14 || d.total > 0"
              class="tabular-nums text-[10px] font-semibold text-[var(--muted)]"
            >
              {{ d.total || '' }}
            </span>
            <div class="flex w-full max-w-[30px] flex-1 items-end">
              <div
                class="flex w-full flex-col justify-end overflow-hidden rounded-[6px] bg-[var(--surface)] transition-all duration-300"
                :style="{ height: d.total > 0 ? `${Math.max(12, Math.round((d.total / maxDailyTotal) * 100))}%` : '4px' }"
              >
                <div
                  v-if="d.failed > 0"
                  class="w-full bg-rose-500/80"
                  :style="{ height: `${Math.round((d.failed / Math.max(1, d.total)) * 100)}%` }"
                ></div>
                <div v-if="d.succeeded > 0" class="w-full flex-1 bg-[var(--accent)]"></div>
              </div>
            </div>
            <span class="mono tabular-nums text-[9.5px] text-[var(--muted)]">
              {{
                dailyStats.length <= 14 || idx === 0 || idx === dailyStats.length - 1 || idx % 5 === 0
                  ? d.date.slice(5)
                  : ''
              }}
            </span>
          </div>
        </div>
      </div>

      <div class="card p-5 lg:col-span-5">
        <div class="mb-4 flex items-baseline justify-between gap-2">
          <h3 class="text-[15px] font-bold tracking-[-0.02em] text-[var(--ink)]">
            近 {{ currentDays }} 天账号活跃度
          </h3>
          <span class="text-xs text-[var(--muted)]">按操作量排序</span>
        </div>

        <div
          v-if="accountStats.length === 0"
          class="rounded-[11px] bg-[var(--surface-alt)] p-7 text-center text-xs text-[var(--muted)]"
        >
          近 {{ currentDays }} 天暂无账号执行日志
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="row in accountStats.slice(0, 6)"
            :key="row.phone"
            type="button"
            class="flex w-full items-center justify-between gap-3 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-left text-xs transition"
            :class="!isSupportRole ? 'cursor-pointer hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]' : 'cursor-default'"
            :title="!isSupportRole ? `点击在账号管理中定位 ${row.phone}` : ''"
            @click="!isSupportRole && drillAccounts({ search: row.phone })"
          >
            <span class="mono truncate font-semibold text-[var(--ink)]">{{ row.phone }}</span>
            <div class="flex shrink-0 items-center gap-2 tabular-nums">
              <span class="font-medium text-emerald-700 dark:text-emerald-400">成功 {{ row.succeeded }}</span>
              <span class="font-medium text-rose-600 dark:text-rose-400">失败 {{ row.failed }}</span>
              <span class="badge badge-gray">
                {{ row.total > 0 ? `${Math.round((row.succeeded / row.total) * 100)}%` : '—' }}
              </span>
            </div>
          </button>
        </div>
      </div>
    </section>

    <!-- Band 5: 分类统计 + 标签健康/配额 + 智能死群诊断 -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <div class="card p-5 lg:col-span-4">
        <div class="mb-3.5 flex items-baseline justify-between">
          <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">操作分类统计</h3>
          <span class="text-[11.5px] text-[var(--muted)]">近 {{ currentDays }} 天</span>
        </div>
        <div
          v-if="opBreakdown.length === 0"
          class="rounded-[10px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
        >
          暂无分类操作数据
        </div>
        <div v-else class="space-y-2">
          <div
            v-for="row in opBreakdown"
            :key="row.category"
            class="rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="font-semibold text-[var(--ink)]">{{ row.category }}</span>
              <span class="tabular-nums text-[var(--muted)]">
                {{ row.succeeded }}/{{ row.total }}
                <span class="ml-1 font-semibold text-[var(--ink)]">
                  ({{ row.total > 0 ? Math.round((row.succeeded / row.total) * 100) : 0 }}%)
                </span>
              </span>
            </div>
            <div class="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface)]">
              <div
                class="h-full rounded-full bg-[var(--accent)] transition-all duration-300"
                :style="{ width: `${row.total > 0 ? Math.round((row.succeeded / row.total) * 100) : 0}%` }"
              ></div>
            </div>
          </div>
        </div>
      </div>

      <div class="card p-5 lg:col-span-4">
        <div class="mb-3.5 flex items-baseline justify-between">
          <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">标签分组健康度</h3>
          <span class="text-[11.5px] text-[var(--muted)]">
            自动回复 {{ store.dashboard?.auto_reply_rules_active ?? 0 }} 条启用
          </span>
        </div>
        <div
          v-if="tagHealth.length === 0"
          class="rounded-[10px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
        >
          暂无账号分组数据
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="row in tagHealth.slice(0, 6)"
            :key="row.tag"
            type="button"
            class="flex w-full items-center justify-between gap-2 rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2 text-left text-xs transition"
            :class="!isSupportRole ? 'cursor-pointer hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]' : 'cursor-default'"
            :title="!isSupportRole ? `点击直达筛选「${row.tag}」分组下的账号` : ''"
            @click="
              !isSupportRole &&
                drillAccounts({
                  tag: row.tag === '未分组' ? '__untagged__' : row.tag.replace(/^#/, ''),
                })
            "
          >
            <span class="truncate font-semibold text-[var(--ink)]">{{ row.tag }}</span>
            <div class="flex shrink-0 items-center gap-2 tabular-nums">
              <span class="text-[var(--muted)]">共 {{ row.total }}</span>
              <span class="text-emerald-700 dark:text-emerald-400">可用 {{ row.valid }}</span>
              <span v-if="row.restricted > 0" class="text-rose-600 dark:text-rose-400">
                受限 {{ row.restricted }}
              </span>
            </div>
          </button>
        </div>

        <div v-if="todayQuotas.length > 0" class="mt-4 border-t border-[var(--line-subtle)] pt-3">
          <div class="mb-2 flex flex-wrap items-center justify-between gap-1 text-[11.5px]">
            <span class="font-medium text-[var(--muted)]">今日单号配额护栏</span>
            <div class="flex items-center gap-2">
              <span class="tabular-nums text-[var(--ink-secondary)]">
                私信 <strong>{{ todayQuotaTotals.direct }}</strong> · 群发
                <strong>{{ todayQuotaTotals.broadcast }}</strong> · 加群
                <strong>{{ todayQuotaTotals.joins }}</strong>
                <template v-if="todayQuotaTotals.invites > 0">
                  · 拉人 <strong>{{ todayQuotaTotals.invites }}</strong>
                </template>
              </span>
              <button
                v-if="store.role === 'admin'"
                type="button"
                class="text-[11px] font-medium text-[var(--accent)] hover:underline"
                @click="emit('navigate', 'settings')"
              >
                配额设置
              </button>
            </div>
          </div>
          <div class="space-y-1.5">
            <button
              v-for="q in todayQuotas.slice(0, 5)"
              :key="q.account_id"
              type="button"
              class="block w-full rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2 text-left text-[11px] transition"
              :class="!isSupportRole ? 'cursor-pointer hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]' : 'cursor-default'"
              :title="!isSupportRole ? `点击在账号管理中定位 ${q.phone || q.label}` : ''"
              @click="!isSupportRole && drillAccounts({ search: q.phone || q.label })"
            >
              <div class="flex items-center justify-between gap-1.5">
                <div class="flex min-w-0 items-center gap-1.5">
                  <span class="mono truncate font-semibold text-[var(--ink)]">{{ q.phone || q.label }}</span>
                  <span v-if="q.is_new_protected" class="badge badge-amber !px-1.5 !py-0 !text-[9.5px]">新号保护</span>
                </div>
                <span class="shrink-0 tabular-nums text-[var(--ink-secondary)]">
                  私 <strong>{{ q.direct_sent }}</strong><template v-if="q.direct_limit">/{{ q.direct_limit }}</template>
                  · 群 <strong>{{ q.broadcast_sent }}</strong><template v-if="q.broadcast_limit">/{{ q.broadcast_limit }}</template>
                  · 加 <strong>{{ q.group_joins }}</strong><template v-if="q.join_limit">/{{ q.join_limit }}</template>
                  <template v-if="(q.group_invites || 0) > 0 || (q.invite_limit || 0) > 0">
                    · 拉 <strong>{{ q.group_invites || 0 }}</strong><template v-if="q.invite_limit">/{{ q.invite_limit }}</template>
                  </template>
                </span>
              </div>
              <div
                v-if="(q.direct_limit || 0) > 0 || (q.broadcast_limit || 0) > 0 || (q.join_limit || 0) > 0 || (q.invite_limit || 0) > 0"
                class="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface)]"
              >
                <div
                  class="h-full rounded-full transition-all duration-300"
                  :class="quotaBarColor(quotaMaxRatio(q))"
                  :style="{ width: `${quotaMaxRatio(q)}%` }"
                ></div>
              </div>
            </button>
          </div>
        </div>
      </div>

      <div class="card flex flex-col p-5 lg:col-span-4">
        <div class="mb-3.5 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <ShieldAlert class="h-4 w-4 text-amber-600 dark:text-amber-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">智能死群诊断</h3>
          </div>
          <div v-if="deadGroups.length > 0 && store.role !== 'support'" class="flex items-center gap-1.5">
            <button
              v-if="deadGroupsInPresetsCount > 0"
              type="button"
              class="btn btn-xs"
              :disabled="cleaningDeadGroups"
              @click="cleanAllDeadGroups"
            >
              <Trash2 class="h-3 w-3" />
              {{ cleaningDeadGroups ? '清理中…' : `清预设 (${deadGroupsInPresetsCount})` }}
            </button>
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="leavingDeadGroups"
              title="自动查找持有这些死群的账号并启动批量退群任务（自动跳过群主）"
              @click="leaveAllDeadGroups"
            >
              <LogOut class="h-3 w-3" />
              {{ leavingDeadGroups ? '启动中…' : '一键退死群' }}
            </button>
          </div>
        </div>

        <div
          v-if="deadGroups.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">未检测到连续失败死群</p>
          <p class="mt-1 text-[11.5px]">同一群组在近 {{ currentDays }} 天群发失败 ≥ 2 次时自动标出</p>
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="dg in deadGroups.slice(0, 5)"
            :key="`${dg.group_id ?? 't'}-${dg.group_title}`"
            type="button"
            class="block w-full rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-left text-xs transition"
            :class="!isSupportRole ? 'cursor-pointer hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]' : 'cursor-default'"
            :title="!isSupportRole ? `点击前往群组资产库排查「${dg.group_title}」覆盖账号与历史健康度` : ''"
            @click="!isSupportRole && drillGroupDirectory({ search: dg.group_id ? String(dg.group_id) : dg.group_title })"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-semibold text-[var(--ink)]" :title="dg.group_title">
                {{ dg.group_title }}
              </span>
              <div class="flex shrink-0 items-center gap-1">
                <span v-if="dg.in_presets > 0" class="badge badge-amber">
                  预设 ×{{ dg.in_presets }}
                </span>
                <span class="badge badge-red tabular-nums">失败 {{ dg.fail_count }}</span>
              </div>
            </div>
            <div class="mt-1 truncate text-[11px] text-[var(--muted)]" :title="dg.last_error">
              {{ dg.last_error || '群发失败（可能禁言/被踢/失效）' }}
            </div>
          </button>
        </div>
      </div>
    </section>

    <!-- Band 6A: 转化归因双榜（来源群组 ROI 排行 + 话术 A/B 变体归因榜） -->
    <section v-if="!isSupportRole" class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <!-- 6 列：来源群组转化 ROI 排行 -->
      <div class="card flex flex-col p-5 lg:col-span-6">
        <div class="mb-3.5 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <TrendingUp class="h-4 w-4 text-[var(--accent)]" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">来源群组转化 ROI 排行</h3>
          </div>
          <button type="button" class="btn btn-xs" @click="drillLeads({ tab: 'pool' })">进入 CRM</button>
        </div>

        <div
          v-if="sourceRoi.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">暂无来源群组转化数据</p>
          <p class="mt-1 text-[11.5px]">通过多群线索采集或关键词监听沉淀线索后，将自动核算各来源群的回复率与成交率</p>
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="row in sourceRoi.slice(0, 6)"
            :key="row.source_group"
            type="button"
            class="block w-full cursor-pointer rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-left text-xs transition hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]"
            :title="`点击在 CRM 线索池筛选来自「${row.source_group}」的全部线索`"
            @click="drillLeads({ tab: 'pool', search: row.source_group })"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-semibold text-[var(--ink)]" :title="row.source_group">
                {{ row.source_group }}
              </span>
              <div class="flex shrink-0 items-center gap-2 tabular-nums">
                <span class="text-[var(--muted)]">线索 {{ row.total }}</span>
                <span class="text-amber-600 dark:text-amber-400">回复 {{ row.reply_rate_pct.toFixed(1) }}%</span>
                <span class="badge badge-green">转化 {{ row.conversion_rate_pct.toFixed(1) }}%</span>
              </div>
            </div>
            <div class="mt-2 flex items-center gap-2">
              <div class="h-1.5 flex-1 overflow-hidden rounded-full bg-[var(--surface)]">
                <div
                  class="h-full rounded-full bg-[var(--accent)] transition-all duration-300"
                  :style="{ width: `${Math.min(100, Math.round(row.reply_rate_pct))}%` }"
                ></div>
              </div>
              <span class="shrink-0 tabular-nums text-[10.5px] text-[var(--muted)]">
                触达 {{ row.contacted }} · 成交 {{ row.converted }}
              </span>
            </div>
          </button>
        </div>
      </div>

      <!-- 6 列：话术 A/B 变体转化归因榜 -->
      <div class="card flex flex-col p-5 lg:col-span-6">
        <div class="mb-3.5 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <Sparkles class="h-4 w-4 text-violet-600 dark:text-violet-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">话术 A/B 转化归因榜</h3>
          </div>
          <button type="button" class="btn btn-xs" @click="emit('navigate', 'direct_list')">去测新话术</button>
        </div>

        <div
          v-if="variantRoi.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">暂无话术变体归因样本</p>
          <p class="mt-1 text-[11.5px]">
            私信触达启用多文案轮播（主文案 + 变体 #2/#3）后，系统将自动追踪每套话术的回复率与成交率排行
          </p>
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="row in variantRoi.slice(0, 6)"
            :key="row.variant"
            type="button"
            class="block w-full cursor-pointer rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-left text-xs transition hover:border-violet-400/60 hover:bg-[var(--surface-hover)]"
            :title="`点击在 CRM 线索池筛选命中话术「${row.variant}」的客户`"
            @click="drillLeads({ tab: 'pool', search: row.variant })"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-semibold text-[var(--ink)]" :title="row.variant">
                {{ row.variant }}
              </span>
              <div class="flex shrink-0 items-center gap-2 tabular-nums">
                <span class="text-[var(--muted)]">触达 {{ row.contacted }}</span>
                <span class="text-amber-600 dark:text-amber-400">回复 {{ row.reply_rate_pct.toFixed(1) }}%</span>
                <span class="badge badge-green">转化 {{ row.conversion_rate_pct.toFixed(1) }}%</span>
              </div>
            </div>
            <div class="mt-2 flex items-center gap-2">
              <div class="h-1.5 flex-1 overflow-hidden rounded-full bg-[var(--surface)]">
                <div
                  class="h-full rounded-full bg-violet-500 transition-all duration-300"
                  :style="{ width: `${Math.min(100, Math.round(row.reply_rate_pct))}%` }"
                ></div>
              </div>
              <span class="shrink-0 tabular-nums text-[10.5px] text-[var(--muted)]">
                回复 {{ row.replied }} · 成交 {{ row.converted }}
              </span>
            </div>
          </button>
        </div>
      </div>
    </section>

    <!-- Band 6B: 失败根因归因 + 团队客服工作量 -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <!-- 6 列：失败根因分类归因 -->
      <div class="card flex flex-col p-5 lg:col-span-6">
        <div class="mb-3.5 flex items-baseline justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <Activity class="h-4 w-4 text-rose-600 dark:text-rose-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">失败根因归因</h3>
          </div>
          <span class="text-[11px] text-[var(--muted)]">近 {{ currentDays }} 天</span>
        </div>

        <div
          v-if="failureReasons.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">近期零失败异常</p>
          <p class="mt-1 text-[11px]">自动按限流 / 代理 / 权限 / 失效归类排查</p>
        </div>
        <div v-else class="space-y-2">
          <button
            v-for="row in failureReasons.slice(0, 6)"
            :key="row.reason"
            type="button"
            class="block w-full rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-left text-xs transition"
            :class="!isSupportRole ? 'cursor-pointer hover:border-rose-400/60 hover:bg-[var(--surface-hover)]' : 'cursor-default'"
            :title="!isSupportRole ? '点击直达审计日志查看近期全部失败与异常明细' : ''"
            @click="!isSupportRole && drillLogs({ quickPreset: 'errors', autoQuery: true })"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-semibold text-[var(--ink)]" :title="row.reason">{{ row.reason }}</span>
              <span class="shrink-0 tabular-nums text-[11px] text-rose-600 dark:text-rose-400">
                {{ row.count }} ({{ row.pct.toFixed(0) }}%)
              </span>
            </div>
            <div class="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface)]">
              <div
                class="h-full rounded-full bg-rose-500/80 transition-all duration-300"
                :style="{ width: `${Math.min(100, Math.max(4, Math.round(row.pct)))}%` }"
              ></div>
            </div>
          </button>
        </div>
      </div>

      <!-- 6 列：团队客服工作量 -->
      <div class="card flex flex-col p-5 lg:col-span-6">
        <div class="mb-3.5 flex items-baseline justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <UserCheck class="h-4 w-4 text-[var(--accent)]" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">团队工作量</h3>
          </div>
          <span class="text-[11px] text-[var(--muted)]">近 {{ currentDays }} 天</span>
        </div>

        <div
          v-if="operatorWorkload.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">暂无客服协作记录</p>
          <p class="mt-1 text-[11px]">收件箱认领跟进与人工回复将自动统计绩效</p>
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="op in operatorWorkload.slice(0, 6)"
            :key="op.operator"
            type="button"
            class="block w-full rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-left text-xs transition"
            :class="!isSupportRole ? 'cursor-pointer hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]' : 'cursor-default'"
            :title="!isSupportRole ? `点击查看操作人 @${op.operator} 的历史审计流水` : ''"
            @click="!isSupportRole && drillLogs({ operator: op.operator, autoQuery: true })"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="truncate font-semibold text-[var(--ink)]">{{ op.operator }}</span>
              <span class="badge badge-blue shrink-0 tabular-nums">跟进 {{ op.claimed_dialogs }}</span>
            </div>
            <div class="mt-1 flex items-center justify-between tabular-nums text-[11px] text-[var(--muted)]">
              <span>客服回复 <strong class="text-[var(--ink)]">{{ op.replies }}</strong></span>
              <span>总操作 <strong class="text-[var(--ink)]">{{ op.total_ops }}</strong></span>
            </div>
          </button>
        </div>
      </div>
    </section>

    <!-- Band 7: 自动回复规则命中榜 + 号池养号孵化进度 -->
    <section class="grid grid-cols-1 gap-3.5 lg:grid-cols-12">
      <!-- 自动回复命中 Top 榜（客服与运营均可见） -->
      <div
        class="card flex flex-col p-5"
        :class="isSupportRole ? 'lg:col-span-12' : 'lg:col-span-6'"
      >
        <div class="mb-3.5 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <Bot class="h-4 w-4 text-emerald-600 dark:text-emerald-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">自动回复规则命中榜</h3>
          </div>
          <button type="button" class="btn btn-xs" @click="emit('navigate', 'auto_reply')">管理规则</button>
        </div>

        <div
          v-if="topAutoReplyRules.length === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">暂无规则命中记录</p>
          <p class="mt-1 text-[11px]">启动私聊或群聊自动回复后，各规则累计命中、AI 接管与群聊触发次数将在此排行</p>
        </div>
        <div v-else class="space-y-1.5">
          <button
            v-for="r in topAutoReplyRules"
            :key="r.id"
            type="button"
            class="block w-full cursor-pointer rounded-[10px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-2 text-left text-xs transition hover:border-emerald-400/60 hover:bg-[var(--surface-hover)]"
            :title="`点击直达自动回复规则库定位「${r.name}」`"
            @click="drillAutoReplyRule(r.name)"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="truncate font-semibold text-[var(--ink)]" :title="r.name">{{ r.name }}</span>
                <span v-if="!r.enabled" class="badge badge-gray !px-1.5 !py-0 !text-[10px]">停用</span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5 tabular-nums text-[11px]">
                <span v-if="r.ai_hit_count > 0" class="badge badge-blue !px-1.5 !py-0">AI {{ r.ai_hit_count }}</span>
                <span v-if="r.group_hit_count > 0" class="badge badge-amber !px-1.5 !py-0">群 {{ r.group_hit_count }}</span>
                <span class="font-bold text-emerald-700 dark:text-emerald-400">命中 {{ r.hit_count }}</span>
              </div>
            </div>
            <div class="mt-1.5 flex items-center gap-2">
              <div class="h-1.5 flex-1 overflow-hidden rounded-full bg-[var(--surface)]">
                <div
                  class="h-full rounded-full bg-emerald-500/80 transition-all duration-300"
                  :style="{ width: `${Math.max(6, Math.round((r.hit_count / maxRuleHits) * 100))}%` }"
                ></div>
              </div>
              <span v-if="r.last_hit_at" class="shrink-0 tabular-nums text-[10.5px] text-[var(--muted)]">
                最近 {{ r.last_hit_at.slice(5, 16) }}
              </span>
            </div>
          </button>
        </div>
      </div>

      <!-- 号池养号孵化与自动毕业进度 -->
      <div v-if="!isSupportRole" class="card flex flex-col p-5 lg:col-span-6">
        <div class="mb-3.5 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <Flame class="h-4 w-4 text-amber-600 dark:text-amber-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">号池养号孵化进度</h3>
          </div>
          <button type="button" class="btn btn-xs" @click="emit('navigate', 'warmup')">去配置养号</button>
        </div>

        <div
          v-if="!warmupSummary || warmupSummary.total_runs === 0"
          class="flex flex-1 flex-col items-center justify-center rounded-[11px] border border-dashed border-[var(--line)] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-semibold text-[var(--ink)]">暂无累计养号记录</p>
          <p class="mt-1 text-[11px]">在「自动养号」开启定时养号与新号自动毕业后，将自动汇总每个账号的孵化次数</p>
        </div>
        <div v-else class="space-y-2.5">
          <div class="grid grid-cols-3 gap-2 text-center">
            <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
              <div class="tabular-nums text-[16px] font-bold text-[var(--ink)]">
                {{ warmupSummary.warmed_accounts }}<span class="text-[11px] font-normal text-[var(--muted)]">/{{ warmupSummary.total_accounts }}</span>
              </div>
              <div class="mt-0.5 text-[10.5px] text-[var(--muted)]">已养号覆盖</div>
            </div>
            <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
              <div class="tabular-nums text-[16px] font-bold text-amber-600 dark:text-amber-400">
                {{ warmupSummary.total_runs }}
              </div>
              <div class="mt-0.5 text-[10.5px] text-[var(--muted)]">累计成功次数</div>
            </div>
            <div class="rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2.5 py-2">
              <div class="tabular-nums text-[16px] font-bold text-emerald-600 dark:text-emerald-400">
                {{ warmupSummary.total_accounts > 0 ? Math.round((warmupSummary.warmed_accounts / warmupSummary.total_accounts) * 100) : 0 }}%
              </div>
              <div class="mt-0.5 text-[10.5px] text-[var(--muted)]">号池孵化率</div>
            </div>
          </div>
          <div class="space-y-1.5">
            <button
              v-for="acc in warmupSummary.top_accounts"
              :key="acc.id"
              type="button"
              class="flex w-full cursor-pointer items-center justify-between gap-2 rounded-[9px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3 py-1.5 text-left text-xs transition hover:border-[var(--accent-ring)] hover:bg-[var(--surface-hover)]"
              :title="`点击在账号管理中定位 ${acc.label}`"
              @click="drillAccounts({ search: acc.label })"
            >
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="truncate font-semibold text-[var(--ink)]">{{ acc.label }}</span>
                <span
                  v-for="t in (acc.tags || []).slice(0, 2)"
                  :key="t"
                  class="badge badge-gray !px-1.5 !py-0 !text-[10px]"
                >#{{ t }}</span>
              </div>
              <span class="badge badge-amber shrink-0 tabular-nums">养号 {{ acc.runs }} 次</span>
            </button>
          </div>
        </div>
      </div>
    </section>
  </div>
</template>
