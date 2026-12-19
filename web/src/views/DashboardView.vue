<script setup lang="ts">
/**
 * 控制台首页概览视图：汇总账号健康度、运行中/可恢复任务、7/14/30 日深度运营报表、标签健康度、操作分类统计、智能死群诊断与快捷入口。
 */
import { computed, ref } from 'vue'
import { ArrowUpRight, History, LogOut, Settings, ShieldAlert, Trash2, UserPlus } from 'lucide-vue-next'
import { api, statusBadgeClass, taskKindName } from '../api/client'
import { askConfirm, refreshDashboard, refreshPresets, store, toast } from '../stores/app'

const emit = defineEmits<{ (e: 'navigate', tab: string): void }>()

const switchingDays = ref(false)
const cleaningDeadGroups = ref(false)
const leavingDeadGroups = ref(false)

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
const proxyPoolSummary = computed(() => store.dashboard?.proxy_pool_summary || null)
const todayQuotas = computed(() => store.dashboard?.today_quotas || [])
const todayQuotaTotals = computed(() => {
  let direct = 0
  let broadcast = 0
  let joins = 0
  for (const q of todayQuotas.value) {
    direct += q.direct_sent
    broadcast += q.broadcast_sent
    joins += q.group_joins
  }
  return { direct, broadcast, joins, total: direct + broadcast + joins }
})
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
    toast(`已清理 ${res.updated_presets} 套预设中共 ${res.removed_targets} 条死群目标`, 'success')
    await Promise.all([refreshPresets(), refreshDashboard()])
  } catch (e: any) {
    toast(e.message || '清理失败', 'error')
  } finally {
    cleaningDeadGroups.value = false
  }
}

async function leaveAllDeadGroups() {
  if (deadGroups.value.length === 0) return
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

const allWorkflows = [
  {
    key: 'history',
    title: '消息历史与聚合收件箱',
    desc: '支持单号浏览与多账号全号未读聚合收件箱，自动识别 777000 验证码并就地回复',
    action: '进入收件箱',
    roles: ['admin', 'operator', 'support'],
  },
  {
    key: 'auto_reply',
    title: '私聊关键词自动回复',
    desc: '按优先级配置关键词/正则/兜底欢迎语与 Spintax，支持冷却防刷屏与高意向告警',
    action: '管理规则',
    roles: ['admin', 'operator', 'support'],
  },
  {
    key: 'accounts',
    title: '账号接入、标签与巡检',
    desc: '批量导入协议号、分组标签筛选、手机号登录主号、双向状态与代理池分配',
    action: '管理账号',
    roles: ['admin', 'operator'],
  },
  {
    key: 'warmup',
    title: '自动化养号与保活',
    desc: '定时浏览公开频道、标记已读、随机 Emoji 互动与收藏夹备忘，模拟真实日常活跃',
    action: '启动养号',
    roles: ['admin', 'operator'],
  },
  {
    key: 'broadcast',
    title: '多轮群发与自动退群',
    desc: '纯文字、图片配文或频道转发，支持模板库、Spintax 随机化与明确失败自动退群',
    action: '新建群发',
    roles: ['admin', 'operator'],
  },
  {
    key: 'leads',
    title: '群成员/发言线索采集',
    desc: '过滤机器人、管理员与防重老用户，支持导出 CSV/TXT 或一键带入指定名单私发',
    action: '开始采集',
    roles: ['admin', 'operator'],
  },
  {
    key: 'direct_keyword',
    title: '关键词实时监听触发',
    desc: '后台持续轮询群聊新消息，命中关键词自动入队私发，异常自动停保',
    action: '配置监听',
    roles: ['admin', 'operator'],
  },
]

const workflows = computed(() => allWorkflows.filter((w) => w.roles.includes(store.role)))
const isSupportRole = computed(() => store.role === 'support')
</script>

<template>
  <div class="space-y-2">
    <!-- Band 1: 12-Col Packed Hero Board (Paper Title Tile + Obsidian Telemetry Tile + Cobalt Action Tile) -->
    <section class="grid grid-cols-1 gap-2 lg:grid-cols-12">
      <!-- 7 Cols: Architectural Title & Actions Tile (NO eyebrow pill!) -->
      <div
        class="card tile-reveal flex min-h-[214px] flex-col justify-between p-6 sm:p-7 lg:col-span-7"
      >
        <div class="max-w-xl">
          <h2 class="text-[26px] font-bold leading-[1.12] tracking-[-0.03em] text-[var(--ink)] sm:text-[30px]">
            多账号运营与任务调度台
          </h2>
          <p class="mt-2.5 text-[13.5px] leading-relaxed text-[var(--muted)]">
            Rust 原生异步服务端驱动，兼容 Telethon 协议号与主号同步；任务进度与私信去重账本支持 SQLite / MySQL 双引擎实时落盘，关闭网页仍持续执行。
          </p>
        </div>

        <div class="mt-6 flex flex-wrap items-center gap-2">
          <template v-if="isSupportRole">
            <button class="btn btn-primary" @click="emit('navigate', 'history')">
              <History class="h-3.5 w-3.5" />
              聚合收件箱
            </button>
            <button class="btn" @click="emit('navigate', 'auto_reply')">
              <ArrowUpRight class="h-3.5 w-3.5" />
              私聊自动回复
            </button>
            <button class="btn" @click="emit('navigate', 'settings')">
              <Settings class="h-3.5 w-3.5" />
              修改个人密码
            </button>
          </template>
          <template v-else>
            <button class="btn btn-primary" @click="emit('navigate', 'accounts')">
              <UserPlus class="h-3.5 w-3.5" />
              导入 / 管理账号
            </button>
            <button class="btn" @click="emit('navigate', 'tasks')">
              <History class="h-3.5 w-3.5" />
              断点恢复
            </button>
            <button class="btn" @click="emit('navigate', 'settings')">
              <Settings class="h-3.5 w-3.5" />
              网络与设置
            </button>
          </template>
        </div>
      </div>

      <!-- 3 Cols: High-Contrast Obsidian Ink Figure Tile -->
      <button
        class="tile-reveal group flex min-h-[190px] cursor-pointer flex-col justify-between rounded-[6px] bg-[#0b0c0e] p-6 text-left text-[#f7f8fa] transition-colors duration-150 hover:bg-[#191c22] dark:bg-[#1e232e] dark:hover:bg-[#272d3b] lg:col-span-3 lg:min-h-[214px]"
        style="animation-delay: 45ms"
        @click="emit('navigate', isSupportRole ? 'history' : 'accounts')"
      >
        <div class="flex w-full items-center justify-between">
          <span class="text-[13px] font-medium opacity-70">已接入账号</span>
          <ArrowUpRight class="h-4 w-4 opacity-50 transition-transform duration-150 group-hover:translate-x-0.5 group-hover:-translate-y-0.5 group-hover:opacity-100" />
        </div>
        <div>
          <div class="tabular-nums text-[56px] font-bold leading-none tracking-[-0.04em]">
            {{ store.dashboard?.accounts_total ?? 0 }}
          </div>
          <div class="mt-3 text-[12.5px] opacity-75">
            可用 {{ store.dashboard?.accounts_valid ?? 0 }} · 受限 {{ store.dashboard?.accounts_restricted ?? 0 }}
          </div>
        </div>
      </button>

      <!-- 2 Cols: Decisive Solid Cobalt Accent Action Tile -->
      <button
        class="tile-reveal group flex min-h-[190px] cursor-pointer flex-col justify-between rounded-[6px] bg-[var(--accent)] p-6 text-left text-white transition-colors duration-150 hover:bg-[var(--accent-hover)] lg:col-span-2 lg:min-h-[214px]"
        style="animation-delay: 85ms"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'broadcast')"
      >
        <div class="flex w-full items-center justify-between">
          <span class="text-[13px] font-medium opacity-80">{{ isSupportRole ? '客服工作台' : '发起调度' }}</span>
          <ArrowUpRight class="h-4.5 w-4.5 transition-transform duration-150 group-hover:translate-x-0.5 group-hover:-translate-y-0.5" />
        </div>
        <div>
          <div class="text-[22px] font-bold leading-tight tracking-[-0.025em]">
            {{ isSupportRole ? '自动回复' : '新建群发' }}
          </div>
          <div class="mt-2 tabular-nums text-[12px] opacity-85">
            当前运行 {{ runningTasks.length }} 项
          </div>
        </div>
      </button>
    </section>

    <!-- Band 2: 12-Col Secondary Telemetry Figures + Stepped Runtime Status Tile -->
    <section class="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-12">
      <button
        class="card-interactive tile-reveal flex flex-col justify-between p-5 text-left lg:col-span-3"
        style="animation-delay: 110ms"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
      >
        <span class="text-[12.5px] font-medium text-[var(--muted)]">运行中任务</span>
        <div class="mt-4">
          <div class="tabular-nums text-[40px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ runningTasks.length }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            累计创建 {{ store.dashboard?.tasks_total ?? 0 }} 个任务
          </div>
        </div>
      </button>

      <button
        class="card-interactive tile-reveal flex flex-col justify-between p-5 text-left lg:col-span-3"
        style="animation-delay: 140ms"
        @click="emit('navigate', isSupportRole ? 'auto_reply' : 'tasks')"
      >
        <span class="text-[12.5px] font-medium text-[var(--muted)]">待恢复断点</span>
        <div class="mt-4">
          <div class="tabular-nums text-[40px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ store.dashboard?.tasks_recoverable ?? 0 }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            已停止或中断 · 支持断点续跑
          </div>
        </div>
      </button>

      <button
        class="card-interactive tile-reveal flex flex-col justify-between p-5 text-left lg:col-span-3"
        style="animation-delay: 170ms"
        @click="emit('navigate', isSupportRole ? 'history' : 'direct_watch')"
      >
        <span class="text-[12.5px] font-medium text-[var(--muted)]">私信去重账本</span>
        <div class="mt-4">
          <div class="tabular-nums text-[40px] font-bold leading-none tracking-[-0.035em] text-[var(--ink)]">
            {{ store.dedup.sent }}
          </div>
          <div class="mt-2 text-[12px] text-[var(--muted)]">
            已确认送达 · 未确认 {{ store.dedup.pending }}
          </div>
        </div>
      </button>

      <!-- Runtime Info Tile (stepped tone surface, zero nested inner box) -->
      <div
        class="tile-reveal flex flex-col justify-between rounded-[6px] bg-[var(--surface-alt)] p-5 lg:col-span-3"
        style="animation-delay: 200ms"
      >
        <div class="flex items-center justify-between">
          <span class="text-[12.5px] font-semibold text-[var(--ink)]">运行环境</span>
          <span class="tabular-nums text-[12px] font-semibold text-[var(--muted)]">
            v{{ store.dashboard?.version || '0.5.0' }}
          </span>
        </div>
        <div class="mt-4 space-y-2 text-[12px]">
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
            <span
              class="truncate font-medium text-[var(--ink)]"
              :title="store.dashboard?.db_label || 'SQLite'"
            >
              {{ store.dashboard?.db_backend === 'mysql' ? 'MySQL' : 'SQLite（内置）' }}
            </span>
          </div>
          <div class="flex items-center justify-between gap-3">
            <span class="shrink-0 text-[var(--muted)]">数据目录</span>
            <code
              class="mono truncate text-[11px] text-[var(--ink-secondary)]"
              :title="store.dashboard?.data_dir || '/data'"
            >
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

    <!-- Band 2.5: 线索池 CRM 漏斗 & 代理资产池健康全景卡片 -->
    <section
      v-if="!isSupportRole && (leadFunnel || proxyPoolSummary)"
      class="grid grid-cols-1 gap-2 lg:grid-cols-12"
    >
      <button
        v-if="leadFunnel"
        class="card-interactive flex flex-wrap items-center justify-between gap-4 p-4 text-left lg:col-span-7"
        @click="emit('navigate', 'leads')"
      >
        <div>
          <div class="flex items-center gap-2">
            <span class="text-[13px] font-semibold text-[var(--ink)]">线索池 CRM 转化漏斗</span>
            <span class="badge badge-blue tabular-nums">共 {{ leadFunnel.total }} 条线索</span>
          </div>
          <div class="mt-2 flex flex-wrap items-center gap-3 text-xs text-[var(--muted)] tabular-nums">
            <span>待触达 <strong class="text-[var(--ink)]">{{ leadFunnel.new_count }}</strong></span>
            <span>已私信 <strong class="text-[var(--ink)]">{{ leadFunnel.contacted }}</strong></span>
            <span>已回复 <strong class="text-[var(--accent)]">{{ leadFunnel.replied }}</strong></span>
            <span>已转化 <strong class="text-emerald-600 dark:text-emerald-400">{{ leadFunnel.converted }}</strong></span>
          </div>
        </div>
        <div class="flex items-center gap-4 text-right tabular-nums">
          <div>
            <div class="text-[10.5px] text-[var(--muted)]">回复率</div>
            <div class="text-[18px] font-bold text-[var(--ink)]">{{ leadFunnel.reply_rate_pct.toFixed(1) }}%</div>
          </div>
          <div>
            <div class="text-[10.5px] text-[var(--muted)]">转化率</div>
            <div class="text-[18px] font-bold text-emerald-600 dark:text-emerald-400">
              {{ leadFunnel.conversion_rate_pct.toFixed(1) }}%
            </div>
          </div>
          <ArrowUpRight class="h-4 w-4 text-[var(--muted)]" />
        </div>
      </button>

      <button
        v-if="proxyPoolSummary"
        class="card-interactive flex flex-wrap items-center justify-between gap-4 p-4 text-left lg:col-span-5"
        :class="
          proxyPoolSummary.failed > 0
            ? 'border-rose-300/80 dark:border-rose-500/40'
            : ''
        "
        @click="emit('navigate', 'accounts')"
      >
        <div>
          <div class="flex items-center gap-2">
            <span class="text-[13px] font-semibold text-[var(--ink)]">持久化代理资产池</span>
            <span
              v-if="proxyPoolSummary.failed > 0"
              class="badge badge-red tabular-nums"
            >
              {{ proxyPoolSummary.failed }} 节点失效
            </span>
            <span v-else class="badge badge-green tabular-nums">
              {{ proxyPoolSummary.total > 0 ? '全部正常' : '未导入' }}
            </span>
          </div>
          <div class="mt-2 flex flex-wrap items-center gap-3 text-xs text-[var(--muted)] tabular-nums">
            <span>总计 <strong class="text-[var(--ink)]">{{ proxyPoolSummary.total }}</strong></span>
            <span>健康 <strong class="text-emerald-600 dark:text-emerald-400">{{ proxyPoolSummary.ok }}</strong></span>
            <span>失效 <strong class="text-rose-600 dark:text-rose-400">{{ proxyPoolSummary.failed }}</strong></span>
            <span>待测 <strong class="text-[var(--ink)]">{{ proxyPoolSummary.untested }}</strong></span>
          </div>
        </div>
        <ArrowUpRight class="h-4 w-4 shrink-0 text-[var(--muted)]" />
      </button>
    </section>

    <!-- Band 3: 12-Col Asymmetric Deck (Filled Bar Workflow Stack + Live Task Feed) -->
    <section class="grid grid-cols-1 gap-2 lg:grid-cols-12">
      <!-- 7 Cols: Filled Bar Workflow Rows (`list` blueprint: replaces 6 identical icon cards) -->
      <div class="card tile-reveal p-5 lg:col-span-7" style="animation-delay: 220ms">
        <div class="mb-3.5 flex items-baseline justify-between">
          <h3 class="text-[15px] font-bold tracking-[-0.015em] text-[var(--ink)]">工作流入口</h3>
          <span class="text-[12px] text-[var(--muted)]">按业务阶段快速直达</span>
        </div>

        <div class="space-y-1.5">
          <button
            v-for="w in workflows"
            :key="w.key"
            class="group flex w-full cursor-pointer items-center justify-between gap-4 rounded-[6px] bg-[var(--surface-alt)] px-4 py-3.5 text-left transition-colors duration-150 hover:bg-[var(--ink-field)] hover:text-[var(--ink-field-text)]"
            @click="emit('navigate', w.key)"
          >
            <div class="min-w-0 flex-1 sm:flex sm:items-baseline sm:gap-4">
              <span class="block shrink-0 text-[13.5px] font-semibold sm:w-40">
                {{ w.title }}
              </span>
              <span class="mt-0.5 block truncate text-[12.5px] text-[var(--muted)] group-hover:text-current group-hover:opacity-75 sm:mt-0">
                {{ w.desc }}
              </span>
            </div>
            <div class="flex shrink-0 items-center gap-1.5 text-[12px] font-semibold">
              <span class="hidden sm:inline">{{ w.action }}</span>
              <ArrowUpRight class="h-3.5 w-3.5 transition-transform duration-150 group-hover:translate-x-0.5 group-hover:-translate-y-0.5" />
            </div>
          </button>
        </div>
      </div>

      <!-- 5 Cols: Live Task Feed Tile -->
      <div class="card tile-reveal flex flex-col p-5 lg:col-span-5" style="animation-delay: 250ms">
        <div class="mb-3.5 flex items-center justify-between">
          <div>
            <h3 class="text-[15px] font-bold tracking-[-0.015em] text-[var(--ink)]">最近任务动态</h3>
          </div>
          <button class="btn btn-xs" @click="emit('navigate', 'tasks')">全部任务</button>
        </div>

        <div
          v-if="recentTasks.length === 0"
          class="flex flex-1 flex-col items-start justify-between rounded-[6px] bg-[var(--surface-alt)] p-5"
        >
          <div>
            <div class="text-[14px] font-semibold text-[var(--ink)]">尚无任务记录</div>
            <p class="mt-1.5 text-[12.5px] leading-relaxed text-[var(--muted)]">
              先在「账号管理」导入
              <code class="mono rounded-[4px] bg-[var(--surface)] px-1.5 py-0.5 text-[11.5px] text-[var(--ink)]">.session + .json</code>
              或 ZIP 压缩包，随后即可创建群发、加群或监控任务。
            </p>
          </div>
          <button class="btn btn-primary btn-sm mt-5" @click="emit('navigate', 'accounts')">
            前往导入账号
          </button>
        </div>

        <div v-else class="space-y-1.5">
          <div
            v-for="t in recentTasks"
            :key="t.id"
            class="flex items-center justify-between gap-3 rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-3 transition-colors hover:bg-[var(--surface-hover)]"
          >
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span class="truncate text-[13px] font-semibold text-[var(--ink)]">{{ t.name }}</span>
                <span class="badge badge-gray">{{ taskKindName(t.kind) }}</span>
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
              <button class="btn btn-xs !bg-[var(--surface)]" @click="store.detailTaskId = t.id">
                明细
              </button>
            </div>
          </div>
        </div>
      </div>
    </section>

    <!-- Band 4: 7/14/30-Day Activity & Success-Rate Analytics + Per-Account Health Leaderboard -->
    <section class="grid grid-cols-1 gap-2 lg:grid-cols-12">
      <div class="card p-5 lg:col-span-7">
        <div class="mb-4 flex flex-wrap items-center justify-between gap-2">
          <div>
            <h3 class="text-[15px] font-bold tracking-[-0.015em] text-[var(--ink)]">
              近 {{ currentDays }} 天操作与成功率趋势
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              共记录 <span class="tabular-nums font-semibold text-[var(--ink)]">{{ rangeTotal }}</span> 次操作，成功
              <span class="tabular-nums font-semibold text-emerald-700 dark:text-emerald-400">{{ rangeSucceeded }}</span> 次（成功率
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
            <button v-if="store.role !== 'support'" class="btn btn-xs" @click="emit('navigate', 'logs')">
              明细日志
            </button>
          </div>
        </div>

        <div
          class="grid h-40 items-end rounded-[6px] bg-[var(--surface-alt)] px-3 pb-3 pt-4"
          :class="dailyStats.length > 14 ? 'gap-1' : 'gap-2'"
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
            <div class="flex w-full max-w-[34px] flex-1 items-end">
              <div
                class="flex w-full flex-col justify-end overflow-hidden rounded-[3px] bg-[var(--surface)] transition-all"
                :style="{ height: d.total > 0 ? `${Math.max(12, Math.round((d.total / maxDailyTotal) * 100))}%` : '4px' }"
              >
                <div
                  v-if="d.failed > 0"
                  class="w-full bg-rose-500/85"
                  :style="{ height: `${Math.round((d.failed / Math.max(1, d.total)) * 100)}%` }"
                ></div>
                <div
                  v-if="d.succeeded > 0"
                  class="w-full flex-1 bg-[var(--accent)]"
                ></div>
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
        <div class="mb-3.5 flex items-baseline justify-between gap-2">
          <h3 class="text-[15px] font-bold tracking-[-0.015em] text-[var(--ink)]">
            近 {{ currentDays }} 天账号活跃度
          </h3>
          <span class="text-xs text-[var(--muted)]">按操作量排序</span>
        </div>

        <div
          v-if="accountStats.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] p-6 text-center text-xs text-[var(--muted)]"
        >
          近 {{ currentDays }} 天暂无账号执行日志
        </div>
        <div v-else class="space-y-1.5">
          <div
            v-for="row in accountStats.slice(0, 6)"
            :key="row.phone"
            class="flex items-center justify-between gap-3 rounded-[6px] bg-[var(--surface-alt)] px-3.5 py-2 text-xs"
          >
            <span class="mono truncate font-semibold text-[var(--ink)]">{{ row.phone }}</span>
            <div class="flex shrink-0 items-center gap-2 tabular-nums">
              <span class="font-medium text-emerald-700 dark:text-emerald-400">成功 {{ row.succeeded }}</span>
              <span class="font-medium text-rose-600 dark:text-rose-400">失败 {{ row.failed }}</span>
              <span class="badge badge-gray">
                {{ row.total > 0 ? `${Math.round((row.succeeded / row.total) * 100)}%` : '—' }}
              </span>
            </div>
          </div>
        </div>
      </div>
    </section>

    <!-- Band 5: Deep Analytics (Op Breakdown + Tag Health / Today Quota + Smart Dead-Group Diagnostics) -->
    <section class="grid grid-cols-1 gap-2 lg:grid-cols-12">
      <!-- 4 Cols: Operation Category Breakdown -->
      <div class="card p-5 lg:col-span-4">
        <div class="mb-3 flex items-baseline justify-between">
          <h3 class="text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">操作分类统计</h3>
          <span class="text-[11.5px] text-[var(--muted)]">近 {{ currentDays }} 天</span>
        </div>
        <div
          v-if="opBreakdown.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          暂无分类操作数据
        </div>
        <div v-else class="space-y-2">
          <div
            v-for="row in opBreakdown"
            :key="row.category"
            class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs"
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
            <div class="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface)]">
              <div
                class="h-full bg-[var(--accent)]"
                :style="{ width: `${row.total > 0 ? Math.round((row.succeeded / row.total) * 100) : 0}%` }"
              ></div>
            </div>
          </div>
        </div>
      </div>

      <!-- 4 Cols: Tag Health & Today Direct Usage -->
      <div class="card p-5 lg:col-span-4">
        <div class="mb-3 flex items-baseline justify-between">
          <h3 class="text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">标签分组健康度</h3>
          <span class="text-[11.5px] text-[var(--muted)]">
            自动回复规则 {{ store.dashboard?.auto_reply_rules_active ?? 0 }} 条启用
          </span>
        </div>
        <div
          v-if="tagHealth.length === 0"
          class="rounded-[6px] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          暂无账号分组数据
        </div>
        <div v-else class="space-y-1.5">
          <div
            v-for="row in tagHealth.slice(0, 6)"
            :key="row.tag"
            class="flex items-center justify-between gap-2 rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs"
          >
            <span class="truncate font-semibold text-[var(--ink)]">{{ row.tag }}</span>
            <div class="flex shrink-0 items-center gap-2 tabular-nums">
              <span class="text-[var(--muted)]">共 {{ row.total }}</span>
              <span class="text-emerald-700 dark:text-emerald-400">可用 {{ row.valid }}</span>
              <span v-if="row.restricted > 0" class="text-rose-600 dark:text-rose-400">
                受限 {{ row.restricted }}
              </span>
            </div>
          </div>
        </div>

        <div v-if="todayQuotas.length > 0" class="mt-3.5 border-t border-[var(--line-subtle)] pt-3">
          <div class="mb-1.5 flex flex-wrap items-center justify-between gap-1 text-[11.5px]">
            <span class="font-medium text-[var(--muted)]">今日三维配额消耗</span>
            <span class="tabular-nums text-[var(--ink-secondary)]">
              私信 <strong>{{ todayQuotaTotals.direct }}</strong> · 群发
              <strong>{{ todayQuotaTotals.broadcast }}</strong> · 加群
              <strong>{{ todayQuotaTotals.joins }}</strong>
            </span>
          </div>
          <div class="flex flex-wrap gap-1.5">
            <span
              v-for="q in todayQuotas.slice(0, 6)"
              :key="q.account_id"
              class="mono rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] text-[var(--ink)]"
              :title="`${q.label}：私信 ${q.direct_sent} / 群发 ${q.broadcast_sent} / 加群 ${q.group_joins}`"
            >
              {{ q.phone || q.label }}:
              <template v-if="q.direct_sent"> 私<strong>{{ q.direct_sent }}</strong></template>
              <template v-if="q.broadcast_sent"> 群<strong>{{ q.broadcast_sent }}</strong></template>
              <template v-if="q.group_joins"> 加<strong>{{ q.group_joins }}</strong></template>
            </span>
          </div>
        </div>
      </div>

      <!-- 4 Cols: Smart Dead-Group Diagnostics -->
      <div class="card flex flex-col p-5 lg:col-span-4">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <ShieldAlert class="h-4 w-4 text-amber-600 dark:text-amber-400" />
            <h3 class="text-[14.5px] font-bold tracking-[-0.015em] text-[var(--ink)]">智能死群诊断</h3>
          </div>
          <div v-if="deadGroups.length > 0 && store.role !== 'support'" class="flex items-center gap-1.5">
            <button
              v-if="deadGroupsInPresetsCount > 0"
              class="btn btn-xs"
              :disabled="cleaningDeadGroups"
              @click="cleanAllDeadGroups"
            >
              <Trash2 class="h-3 w-3" />
              {{ cleaningDeadGroups ? '清理中…' : `清预设 (${deadGroupsInPresetsCount})` }}
            </button>
            <button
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
          class="flex flex-1 flex-col items-center justify-center rounded-[6px] bg-[var(--surface-alt)] p-5 text-center text-xs text-[var(--muted)]"
        >
          <p class="font-medium text-[var(--ink)]">未检测到连续失败死群</p>
          <p class="mt-1 text-[11.5px]">当同一群组在近 {{ currentDays }} 天群发失败 ≥ 2 次时自动标出</p>
        </div>
        <div v-else class="space-y-1.5">
          <div
            v-for="dg in deadGroups.slice(0, 5)"
            :key="`${dg.group_id ?? 't'}-${dg.group_title}`"
            class="rounded-[6px] bg-[var(--surface-alt)] px-3 py-2 text-xs"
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
          </div>
        </div>
      </div>
    </section>
  </div>
</template>
