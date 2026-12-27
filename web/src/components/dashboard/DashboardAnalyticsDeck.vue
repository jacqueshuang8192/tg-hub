<script setup lang="ts">
/**
 * 运营驾驶舱深度分析面板（4 视图分页签：账号与风控 / 转化与 ROI / 活跃与养号 / 客服与自动回复）。
 *
 * 将原本纵向堆叠的 11 张次级榜单卡片收口为按业务主题切换的清晰双栏工作台，
 * 完整保留全部下钻入口、死群清理/一键退死群操作与配额护栏进度条。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import {
  Activity,
  Bot,
  Flame,
  LogOut,
  ShieldAlert,
  Sparkles,
  Trash2,
  TrendingUp,
  UserCheck,
  Users,
} from 'lucide-vue-next'
import { accountRoleTypeMeta, api, isAccountUnavailable, type AccountRoleRecord } from '../../api/client'
import {
  askConfirm,
  refreshDashboard,
  refreshPresets,
  store,
  toast,
  type AccountsPresetFilter,
  type GroupDirPresetFilter,
  type LeadsPresetFilter,
  type LogsPresetFilter,
} from '../../stores/app'

export type AnalyticsTabKey = 'risk' | 'growth' | 'activity' | 'support'

const props = defineProps<{
  currentDays: number
  isSupportRole: boolean
  activeTab?: AnalyticsTabKey
}>()

const emit = defineEmits<{
  (e: 'navigate', tab: string): void
  (e: 'update:activeTab', tab: AnalyticsTabKey): void
}>()

const internalTab = ref<AnalyticsTabKey>(props.isSupportRole ? 'support' : 'risk')

const currentTab = computed<AnalyticsTabKey>({
  get() {
    const val = props.activeTab ?? internalTab.value
    if (props.isSupportRole && val !== 'support') return 'support'
    return val
  },
  set(v) {
    internalTab.value = v
    emit('update:activeTab', v)
  },
})

watch(
  () => props.isSupportRole,
  (support) => {
    if (support) currentTab.value = 'support'
  },
  { immediate: true },
)

const cleaningDeadGroups = ref(false)
const leavingDeadGroups = ref(false)
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
})

const accountStats = computed(() => store.dashboard?.account_stats || [])
const opBreakdown = computed(() => store.dashboard?.op_breakdown || [])
const tagHealth = computed(() => store.dashboard?.tag_health || [])
const deadGroups = computed(() => store.dashboard?.dead_groups || [])
const leadFunnel = computed(() => store.dashboard?.lead_funnel || null)
const todayQuotas = computed(() => store.dashboard?.today_quotas || [])
const sourceRoi = computed(() => store.dashboard?.source_roi || [])
const variantRoi = computed(() => store.dashboard?.variant_roi || [])
const operatorWorkload = computed(() => store.dashboard?.operator_workload || [])
const failureReasons = computed(() => store.dashboard?.failure_reasons || [])
const topAutoReplyRules = computed(() => store.dashboard?.top_auto_reply_rules || [])
const warmupSummary = computed(() => store.dashboard?.warmup_summary || null)
const botsSummary = computed(() => store.dashboard?.bots_summary || null)
const roleAnalytics = computed(() => store.roleAnalytics7d)
const pendingRoleDraftsCount = computed(
  () => (store.roleDigestDrafts || []).filter((d) => d.status === 'pending').length,
)
const scheduledRolesCount = computed(
  () => store.accountRoles.filter((r) => r.enabled && r.schedule_enabled).length,
)

function roleRiskBadge(r: AccountRoleRecord): { label: string; tone: 'red' | 'amber' } | null {
  if (!r.enabled) return null
  const accMap = new Map(store.accounts.map((a) => [a.id, a]))
  const healthyCount = (r.account_ids || []).filter((id) => {
    const a = accMap.get(id)
    return a && !isAccountUnavailable(a.status)
  }).length
  if ((r.account_ids || []).length > 0 && healthyCount === 0) {
    return { label: '无健康号', tone: 'red' }
  }
  const degradedSources = (store.roleSourceHealthMap[r.id] || []).filter(
    (s) => s.consecutive_failures >= 2,
  ).length
  if (degradedSources > 0) {
    return { label: `${degradedSources} 源降级`, tone: 'amber' }
  }
  const stat = roleAnalytics.value?.per_role?.[r.id]
  if (stat && stat.runs_7d >= 2 && stat.success_rate_pct < 60) {
    return { label: `低成功率 ${stat.success_rate_pct}%`, tone: 'amber' }
  }
  return null
}

const degradedRolesCount = computed(
  () => store.accountRoles.filter((r) => roleRiskBadge(r) !== null).length,
)

function failureReasonRemediation(
  reason: string,
): { label: string; run: () => void } | null {
  const s = (reason || '').toLowerCase()
  if (/禁言|无权|write_forbidden|banned|被踢|只读|踢出|chat_restricted/.test(s)) {
    return {
      label: '查禁言群 →',
      run: () => drillGroupDirectory({ scope: 'write_blocked' }),
    }
  }
  if (/代理|proxy|超时|timeout|连接|网络|socket|eof|reset/.test(s)) {
    return {
      label: '排查代理 →',
      run: () => drillAccounts({ status: 'all' }),
    }
  }
  if (/peer_flood|反垃圾|限流|flood|频繁/.test(s)) {
    return {
      label: '查受限号 →',
      run: () => drillAccounts({ status: 'restricted' }),
    }
  }
  if (/失效|冻结|auth_key|deactivated|frozen|封禁|登录/.test(s)) {
    return {
      label: '查失效号 →',
      run: () => drillAccounts({ status: 'invalid' }),
    }
  }
  if (/隐私|privacy|拉群|私信/.test(s)) {
    return {
      label: '查线索池 →',
      run: () => drillLeads({ tab: 'pool' }),
    }
  }
  return null
}

const rankedAccountRoles = computed(() => {
  const per = roleAnalytics.value?.per_role || {}
  return [...store.accountRoles]
    .sort((a, b) => {
      const ra = per[a.id]?.runs_7d ?? 0
      const rb = per[b.id]?.runs_7d ?? 0
      return rb - ra || (b.total_runs || 0) - (a.total_runs || 0)
    })
    .slice(0, 6)
})

function openRoleInMatrix(roleName?: string, presetStatus?: 'degraded') {
  if (roleName) store.rolesPresetSearch = roleName
  if (presetStatus) store.rolesPresetStatus = presetStatus
  emit('navigate', 'roles')
}

const maxRuleHits = computed(() =>
  Math.max(1, ...topAutoReplyRules.value.map((r) => r.hit_count || 0)),
)
const deadGroupsInPresetsCount = computed(() =>
  deadGroups.value.filter((g) => g.in_presets > 0).length,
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

const riskAlertCount = computed(() => deadGroups.value.length + failureReasons.value.length)

const tabs = computed(() => {
  if (props.isSupportRole) {
    return [
      {
        key: 'support' as AnalyticsTabKey,
        label: '客服与自动回复',
        icon: Bot,
        badge: topAutoReplyRules.value.length > 0 ? String(topAutoReplyRules.value.length) : '',
        tone: 'neutral' as const,
      },
    ]
  }
  return [
    {
      key: 'risk' as AnalyticsTabKey,
      label: '账号与风控',
      icon: ShieldAlert,
      badge: deadGroups.value.length > 0 ? `${deadGroups.value.length} 死群` : '',
      tone: deadGroups.value.length > 0 ? ('danger' as const) : ('neutral' as const),
    },
    {
      key: 'growth' as AnalyticsTabKey,
      label: '转化与 ROI',
      icon: TrendingUp,
      badge:
        leadFunnel.value && leadFunnel.value.total > 0
          ? leadFunnel.value.conversion_rate_pct > 0
            ? `${leadFunnel.value.conversion_rate_pct.toFixed(0)}%`
            : `${leadFunnel.value.total} 线索`
          : '',
      tone:
        leadFunnel.value && leadFunnel.value.conversion_rate_pct > 0
          ? ('accent' as const)
          : ('neutral' as const),
    },
    {
      key: 'activity' as AnalyticsTabKey,
      label: '活跃与养号',
      icon: Flame,
      badge: warmupSummary.value && warmupSummary.value.total_runs > 0 ? `${warmupSummary.value.total_runs} 次` : '',
      tone: 'neutral' as const,
    },
    {
      key: 'support' as AnalyticsTabKey,
      label: '客服与自动回复',
      icon: Bot,
      badge: (store.dashboard?.auto_reply_rules_active ?? 0) > 0 ? `${store.dashboard?.auto_reply_rules_active} 启用` : '',
      tone: 'neutral' as const,
    },
  ]
})

function drillAccounts(filter: AccountsPresetFilter) {
  if (props.isSupportRole) return
  store.accountsPresetFilter = filter
  emit('navigate', 'accounts')
}

function drillLogs(filter: LogsPresetFilter) {
  if (props.isSupportRole) return
  store.logsPresetFilter = filter
  emit('navigate', 'logs')
}

function drillGroupDirectory(filter: GroupDirPresetFilter) {
  if (props.isSupportRole) return
  store.groupDirPresetFilter = filter
  emit('navigate', 'group_directory')
}

function drillLeads(filter: LeadsPresetFilter) {
  if (props.isSupportRole) return
  store.leadsPresetFilter = filter
  emit('navigate', 'leads')
}

function drillAutoReplyRule(ruleName: string) {
  store.autoReplyOpenTab = 'rules'
  store.autoReplyPresetSearch = ruleName
  emit('navigate', 'auto_reply')
}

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

async function cleanAllDeadGroups() {
  if (cleaningDeadGroups.value || leavingDeadGroups.value) return
  const targets = deadGroups.value.filter((g) => g.in_presets > 0)
  if (targets.length === 0) {
    toast('当前没有存在于目标预设中的死群需要清理', 'info')
    return
  }
  cleaningDeadGroups.value = true
  try {
    const ok = await askConfirm({
      title: '一键清理目标预设中的死群',
      message: `将从全部已保存的目标群组预设中移除 ${targets.length} 个连续群发失败的死群（仅修改预设，不执行退群）。确认继续？`,
      confirmText: '确认清理',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const group_ids = targets.map((g) => g.group_id).filter((id): id is number => id !== null)
    const group_titles = targets.map((g) => g.group_title).filter(Boolean)
    const res = await api.cleanDeadGroupsFromPresets({ group_ids, group_titles })
    if (isUnmounted) return
    const deletedHint =
      res.deleted_presets && res.deleted_presets > 0
        ? `（并自动删除 ${res.deleted_presets} 套已空预设）`
        : ''
    toast(`已清理 ${res.updated_presets} 套预设中共 ${res.removed_targets} 条死群目标${deletedHint}`, 'success')
    await Promise.all([refreshPresets(), refreshDashboard()])
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清理失败', 'error')
  } finally {
    if (!isUnmounted) cleaningDeadGroups.value = false
  }
}

async function leaveAllDeadGroups() {
  if (leavingDeadGroups.value || cleaningDeadGroups.value || deadGroups.value.length === 0) return
  const snapshot = [...deadGroups.value]
  leavingDeadGroups.value = true
  try {
    const ok = await askConfirm({
      title: '一键发起退出死群任务',
      message: `将根据各账号本地已加群缓存与目标预设，自动找出持有这 ${snapshot.length} 个连续失败死群的健康账号并启动批量退群任务（自动跳过群主保护）。\n\n退出后不可自动撤回，确认继续？`,
      confirmText: '立即退死群',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const group_ids = snapshot
      .map((g) => g.group_id)
      .filter((id): id is number => id !== null)
    const group_titles = snapshot.map((g) => g.group_title).filter(Boolean)
    const res = await api.leaveDeadGroups({ group_ids, group_titles, interval: 5, interval_max: 12 })
    if (isUnmounted) return
    toast(
      `已启动死群退群任务（共 ${res.target_count} 个目标${res.skipped_creators > 0 ? `，保护跳过群主 ${res.skipped_creators} 个` : ''}）`,
      'success',
    )
    store.detailTaskId = res.task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '发起退死群失败', 'error')
  } finally {
    if (!isUnmounted) leavingDeadGroups.value = false
  }
}
</script>

<template>
  <section class="card overflow-hidden">
    <!-- 顶部主题切换条 -->
    <div class="flex flex-wrap items-center justify-between gap-3 border-b border-[var(--line-subtle)] px-5 py-3">
      <div class="flex flex-wrap items-center gap-1">
        <button
          v-for="tab in tabs"
          :key="tab.key"
          type="button"
          class="inline-flex cursor-pointer items-center gap-1.5 rounded-[9px] px-3 py-1.5 text-[12.5px] font-medium transition-colors"
          :class="
            currentTab === tab.key
              ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
              : 'text-[var(--muted)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]'
          "
          @click="currentTab = tab.key"
        >
          <component :is="tab.icon" class="h-3.5 w-3.5" />
          <span>{{ tab.label }}</span>
          <span
            v-if="tab.badge"
            class="rounded-full px-1.5 py-0.5 text-[10px] font-semibold leading-none tabular-nums"
            :class="
              tab.tone === 'danger'
                ? 'bg-rose-500/15 text-rose-600 dark:text-rose-400'
                : tab.tone === 'accent'
                  ? 'bg-[var(--accent-soft)] text-[var(--accent)]'
                  : 'bg-[var(--surface-alt)] text-[var(--muted)]'
            "
          >
            {{ tab.badge }}
          </span>
        </button>
      </div>
      <span class="text-[11.5px] text-[var(--muted)] tabular-nums">
        统计周期：近 {{ currentDays }} 天
        <template v-if="currentTab === 'risk' && riskAlertCount === 0">· 暂无风控异常</template>
      </span>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 1: 账号与风控（标签健康 / 配额护栏 / 死群诊断 / 失败根因）      -->
    <!-- ================================================================ -->
    <div v-if="currentTab === 'risk' && !isSupportRole" class="grid grid-cols-1 divide-y divide-[var(--line-subtle)] lg:grid-cols-2 lg:divide-x lg:divide-y-0">
      <!-- 左半区：标签分组健康 + 今日单号配额护栏 -->
      <div class="divide-y divide-[var(--line-subtle)]">
        <!-- 标签分组健康度 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <Users class="h-3.5 w-3.5 text-[var(--accent)]" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">标签分组健康度</h4>
            </div>
            <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="drillAccounts({ status: 'all' })">
              管理分组
            </button>
          </div>
          <div v-if="tagHealth.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
            暂无账号标签分组数据
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="row in tagHealth.slice(0, 6)"
              :key="row.tag"
              type="button"
              class="-mx-2 flex w-[calc(100%+1rem)] cursor-pointer items-center justify-between gap-2 rounded-[7px] px-2 py-2 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击直达筛选「${row.tag}」分组下的账号`"
              @click="drillAccounts({ tag: row.tag === '未分组' ? '__untagged__' : row.tag.replace(/^#/, '') })"
            >
              <span class="truncate font-medium text-[var(--ink)]">{{ row.tag }}</span>
              <div class="flex shrink-0 items-center gap-2.5 tabular-nums">
                <span class="text-[var(--muted)]">共 {{ row.total }}</span>
                <span class="font-medium text-emerald-600 dark:text-emerald-400">可用 {{ row.valid }}</span>
                <span v-if="row.restricted > 0" class="font-medium text-rose-600 dark:text-rose-400">受限 {{ row.restricted }}</span>
              </div>
            </button>
          </div>
        </div>

        <!-- 今日单号配额护栏 -->
        <div class="p-5">
          <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-2">
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">今日单号配额护栏</h4>
              <span v-if="todayQuotaTotals.total > 0" class="text-[11px] text-[var(--muted)] tabular-nums">
                私 {{ todayQuotaTotals.direct }} · 群 {{ todayQuotaTotals.broadcast }} · 加 {{ todayQuotaTotals.joins }}<template v-if="todayQuotaTotals.invites > 0"> · 拉 {{ todayQuotaTotals.invites }}</template>
              </span>
            </div>
            <button
              v-if="store.role === 'admin'"
              type="button"
              class="text-[11.5px] font-medium text-[var(--accent)] hover:underline"
              @click="emit('navigate', 'settings')"
            >
              配额设置
            </button>
          </div>
          <div v-if="todayQuotas.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
            今日尚无发送、加群或拉人配额消耗
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="q in todayQuotas.slice(0, 5)"
              :key="q.account_id"
              type="button"
              class="-mx-2 block w-[calc(100%+1rem)] cursor-pointer rounded-[7px] px-2 py-2 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击定位 ${q.phone || q.label}`"
              @click="drillAccounts({ search: q.phone || q.label })"
            >
              <div class="flex items-center justify-between gap-2">
                <div class="flex min-w-0 items-center gap-1.5">
                  <span class="mono truncate font-medium text-[var(--ink)]">{{ q.phone || q.label }}</span>
                  <span v-if="q.is_new_protected" class="badge badge-amber !px-1.5 !py-0 !text-[9.5px]">新号保护</span>
                </div>
                <span class="shrink-0 text-[11px] text-[var(--muted)] tabular-nums">
                  私 <strong class="text-[var(--ink)]">{{ q.direct_sent }}</strong><template v-if="q.direct_limit">/{{ q.direct_limit }}</template>
                  · 群 <strong class="text-[var(--ink)]">{{ q.broadcast_sent }}</strong><template v-if="q.broadcast_limit">/{{ q.broadcast_limit }}</template>
                  · 加 <strong class="text-[var(--ink)]">{{ q.group_joins }}</strong><template v-if="q.join_limit">/{{ q.join_limit }}</template>
                  <template v-if="(q.group_invites || 0) > 0 || (q.invite_limit || 0) > 0">
                    · 拉 <strong class="text-[var(--ink)]">{{ q.group_invites || 0 }}</strong><template v-if="q.invite_limit">/{{ q.invite_limit }}</template>
                  </template>
                </span>
              </div>
              <div
                v-if="(q.direct_limit || 0) > 0 || (q.broadcast_limit || 0) > 0 || (q.join_limit || 0) > 0 || (q.invite_limit || 0) > 0"
                class="mt-1.5 h-1 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]"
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

      <!-- 右半区：智能死群诊断 + 失败根因归因 -->
      <div class="divide-y divide-[var(--line-subtle)]">
        <!-- 智能死群诊断 -->
        <div class="p-5">
          <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <ShieldAlert class="h-3.5 w-3.5 text-amber-500" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">智能死群诊断</h4>
            </div>
            <div v-if="deadGroups.length > 0" class="flex items-center gap-1.5">
              <button
                v-if="deadGroupsInPresetsCount > 0"
                type="button"
                class="btn btn-xs"
                :disabled="cleaningDeadGroups || leavingDeadGroups"
                @click="cleanAllDeadGroups"
              >
                <Trash2 class="h-3 w-3" />
                {{ cleaningDeadGroups ? '清理中…' : `清预设 (${deadGroupsInPresetsCount})` }}
              </button>
              <button
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="leavingDeadGroups || cleaningDeadGroups"
                title="自动查找持有这些死群的账号并启动批量退群任务（自动跳过群主）"
                @click="leaveAllDeadGroups"
              >
                <LogOut class="h-3 w-3" />
                {{ leavingDeadGroups ? '启动中…' : '一键退死群' }}
              </button>
            </div>
          </div>
          <div v-if="deadGroups.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
            未检测到连续失败死群（近 {{ currentDays }} 天同群失败 ≥ 2 次时自动标出）
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="dg in deadGroups.slice(0, 5)"
              :key="`${dg.group_id ?? 't'}-${dg.group_title}`"
              type="button"
              class="-mx-2 block w-[calc(100%+1rem)] cursor-pointer rounded-[7px] px-2 py-2 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击前往群组资产库排查「${dg.group_title}」`"
              @click="drillGroupDirectory({ search: dg.group_id ? String(dg.group_id) : dg.group_title })"
            >
              <div class="flex items-center justify-between gap-2">
                <span class="truncate font-medium text-[var(--ink)]" :title="dg.group_title">{{ dg.group_title }}</span>
                <div class="flex shrink-0 items-center gap-1">
                  <span v-if="dg.in_presets > 0" class="badge badge-amber !px-1.5 !py-0 !text-[10px]">预设 ×{{ dg.in_presets }}</span>
                  <span class="badge badge-red !px-1.5 !py-0 !text-[10px] tabular-nums">失败 {{ dg.fail_count }}</span>
                </div>
              </div>
              <div class="mt-0.5 truncate text-[11px] text-[var(--muted)]" :title="dg.last_error">
                {{ dg.last_error || '群发失败（可能禁言/被踢/失效）' }}
              </div>
            </button>
          </div>
        </div>

        <!-- 失败根因归因 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <Activity class="h-3.5 w-3.5 text-rose-500" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">失败根因归因</h4>
            </div>
            <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="drillLogs({ quickPreset: 'errors', autoQuery: true })">
              异常日志
            </button>
          </div>
          <div v-if="failureReasons.length === 0" class="py-6 text-center text-xs text-[var(--muted)]">
            近 {{ currentDays }} 天零失败异常，自动按限流 / 代理 / 权限 / 失效归类
          </div>
          <div v-else class="space-y-2.5">
            <div
              v-for="row in failureReasons.slice(0, 6)"
              :key="row.reason"
              class="text-xs"
            >
              <div class="flex items-center justify-between gap-2">
                <button
                  type="button"
                  class="min-w-0 flex-1 cursor-pointer truncate text-left font-medium text-[var(--ink)] hover:text-[var(--accent)]"
                  :title="`${row.reason}（点击直达错误日志）`"
                  @click="drillLogs({ quickPreset: 'errors', autoQuery: true })"
                >
                  {{ row.reason }}
                </button>
                <div class="flex shrink-0 items-center gap-2">
                  <button
                    v-if="failureReasonRemediation(row.reason)"
                    type="button"
                    class="cursor-pointer rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10.5px] font-medium text-[var(--accent)] hover:bg-[var(--accent-soft)]"
                    @click="failureReasonRemediation(row.reason)?.run()"
                  >
                    {{ failureReasonRemediation(row.reason)?.label }}
                  </button>
                  <span class="text-[11px] font-medium text-rose-600 tabular-nums dark:text-rose-400">
                    {{ row.count }} 次 ({{ row.pct.toFixed(0) }}%)
                  </span>
                </div>
              </div>
              <div class="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]">
                <div
                  class="h-full rounded-full bg-rose-500/80 transition-all duration-300"
                  :style="{ width: `${Math.min(100, Math.max(4, Math.round(row.pct)))}%` }"
                ></div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 2: 转化与 ROI（CRM 漏斗条 + 来源群 ROI + 话术 A/B 归因）        -->
    <!-- ================================================================ -->
    <div v-else-if="currentTab === 'growth' && !isSupportRole" class="divide-y divide-[var(--line-subtle)]">
      <!-- CRM 漏斗全览条 -->
      <div v-if="leadFunnel" class="flex flex-wrap items-center justify-between gap-4 bg-[var(--surface-alt)]/55 px-5 py-4">
        <div class="flex flex-wrap items-center gap-5 text-xs tabular-nums">
          <div>
            <div class="text-[11px] text-[var(--muted)]">待触达</div>
            <div class="mt-0.5 text-[18px] font-bold text-[var(--ink)]">{{ leadFunnel.new_count }}</div>
          </div>
          <span class="text-[var(--muted)]/50">→</span>
          <div>
            <div class="text-[11px] text-[var(--muted)]">已私信</div>
            <div class="mt-0.5 text-[18px] font-bold text-[var(--ink)]">{{ leadFunnel.contacted }}</div>
          </div>
          <span class="text-[var(--muted)]/50">→</span>
          <div>
            <div class="text-[11px] text-[var(--muted)]">已回复 ({{ leadFunnel.reply_rate_pct.toFixed(1) }}%)</div>
            <div class="mt-0.5 text-[18px] font-bold text-[var(--accent)]">{{ leadFunnel.replied }}</div>
          </div>
          <span class="text-[var(--muted)]/50">→</span>
          <div>
            <div class="text-[11px] text-[var(--muted)]">已转化 ({{ leadFunnel.conversion_rate_pct.toFixed(1) }}%)</div>
            <div class="mt-0.5 text-[18px] font-bold text-emerald-600 dark:text-emerald-400">{{ leadFunnel.converted }}</div>
          </div>
        </div>
        <button type="button" class="btn btn-sm" @click="drillLeads({ tab: 'pool' })">
          进入 CRM 线索池
        </button>
      </div>

      <!-- 双栏归因榜 -->
      <div class="grid grid-cols-1 divide-y divide-[var(--line-subtle)] lg:grid-cols-2 lg:divide-x lg:divide-y-0">
        <!-- 来源群组转化 ROI 排行 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <TrendingUp class="h-3.5 w-3.5 text-[var(--accent)]" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">来源群组转化 ROI 排行</h4>
            </div>
            <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="drillLeads({ tab: 'pool' })">
              查看线索
            </button>
          </div>
          <div v-if="sourceRoi.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
            通过多群线索采集或关键词监听沉淀线索后，将自动核算各来源群的回复率与成交率
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="row in sourceRoi.slice(0, 6)"
              :key="row.source_group"
              type="button"
              class="-mx-2 block w-[calc(100%+1rem)] cursor-pointer rounded-[7px] px-2 py-2.5 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击在 CRM 筛选来自「${row.source_group}」的线索`"
              @click="drillLeads({ tab: 'pool', search: row.source_group })"
            >
              <div class="flex items-center justify-between gap-2">
                <span class="truncate font-medium text-[var(--ink)]">{{ row.source_group }}</span>
                <div class="flex shrink-0 items-center gap-2 tabular-nums">
                  <span class="text-[var(--muted)]">线索 {{ row.total }}</span>
                  <span class="text-amber-600 dark:text-amber-400">回复 {{ row.reply_rate_pct.toFixed(1) }}%</span>
                  <span class="badge !px-1.5 !py-0 !text-[10px]" :class="row.conversion_rate_pct > 0 ? 'badge-green' : 'badge-gray'">转化 {{ row.conversion_rate_pct.toFixed(1) }}%</span>
                </div>
              </div>
              <div class="mt-1.5 flex items-center gap-2">
                <div class="h-1 flex-1 overflow-hidden rounded-full bg-[var(--surface-alt)]">
                  <div
                    class="h-full rounded-full bg-[var(--accent)]"
                    :style="{ width: `${Math.min(100, Math.round(row.reply_rate_pct))}%` }"
                  ></div>
                </div>
                <span class="shrink-0 text-[10.5px] text-[var(--muted)] tabular-nums">
                  触达 {{ row.contacted }} · 成交 {{ row.converted }}
                </span>
              </div>
            </button>
          </div>
        </div>

        <!-- 话术 A/B 转化归因榜 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <Sparkles class="h-3.5 w-3.5 text-violet-500" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">话术 A/B 转化归因榜</h4>
            </div>
            <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="emit('navigate', 'direct_list')">
              去测新话术
            </button>
          </div>
          <div v-if="variantRoi.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
            私信触达启用多文案轮播（主文案 + 变体 #2/#3）后，自动追踪各话术回复率与成交率
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="row in variantRoi.slice(0, 6)"
              :key="row.variant"
              type="button"
              class="-mx-2 block w-[calc(100%+1rem)] cursor-pointer rounded-[7px] px-2 py-2.5 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击在 CRM 筛选命中话术「${row.variant}」的客户`"
              @click="drillLeads({ tab: 'pool', search: row.variant })"
            >
              <div class="flex items-center justify-between gap-2">
                <span class="truncate font-medium text-[var(--ink)]">{{ row.variant }}</span>
                <div class="flex shrink-0 items-center gap-2 tabular-nums">
                  <span class="text-[var(--muted)]">触达 {{ row.contacted }}</span>
                  <span class="text-amber-600 dark:text-amber-400">回复 {{ row.reply_rate_pct.toFixed(1) }}%</span>
                  <span class="badge !px-1.5 !py-0 !text-[10px]" :class="row.conversion_rate_pct > 0 ? 'badge-green' : 'badge-gray'">转化 {{ row.conversion_rate_pct.toFixed(1) }}%</span>
                </div>
              </div>
              <div class="mt-1.5 flex items-center gap-2">
                <div class="h-1 flex-1 overflow-hidden rounded-full bg-[var(--surface-alt)]">
                  <div
                    class="h-full rounded-full bg-violet-500"
                    :style="{ width: `${Math.min(100, Math.round(row.reply_rate_pct))}%` }"
                  ></div>
                </div>
                <span class="shrink-0 text-[10.5px] text-[var(--muted)] tabular-nums">
                  回复 {{ row.replied }} · 成交 {{ row.converted }}
                </span>
              </div>
            </button>
          </div>
        </div>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 3: 活跃与养号（账号活跃榜 / 养号孵化进度 / 操作分类明细）       -->
    <!-- ================================================================ -->
    <div v-else-if="currentTab === 'activity' && !isSupportRole" class="divide-y divide-[var(--line-subtle)]">
      <div class="grid grid-cols-1 divide-y divide-[var(--line-subtle)] lg:grid-cols-2 lg:divide-x lg:divide-y-0">
        <!-- 近 N 天账号活跃度 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">近 {{ currentDays }} 天账号活跃度</h4>
            <span class="text-[11px] text-[var(--muted)]">按执行量排序</span>
          </div>
          <div v-if="accountStats.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
            近 {{ currentDays }} 天暂无账号执行日志
          </div>
          <div v-else class="divide-y divide-[var(--line-subtle)]">
            <button
              v-for="row in accountStats.slice(0, 6)"
              :key="row.phone"
              type="button"
              class="-mx-2 flex w-[calc(100%+1rem)] cursor-pointer items-center justify-between gap-3 rounded-[7px] px-2 py-2 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
              :title="`点击在账号管理中定位 ${row.phone}`"
              @click="drillAccounts({ search: row.phone })"
            >
              <span class="mono truncate font-medium text-[var(--ink)]">{{ row.phone }}</span>
              <div class="flex shrink-0 items-center gap-2.5 tabular-nums">
                <span class="text-emerald-600 dark:text-emerald-400">成功 {{ row.succeeded }}</span>
                <span class="text-rose-600 dark:text-rose-400">失败 {{ row.failed }}</span>
                <span class="badge badge-gray !px-1.5 !py-0 !text-[10.5px]">
                  {{ row.total > 0 ? `${Math.round((row.succeeded / row.total) * 100)}%` : '—' }}
                </span>
              </div>
            </button>
          </div>
        </div>

        <!-- 号池养号孵化进度 -->
        <div class="p-5">
          <div class="mb-3 flex items-center justify-between gap-2">
            <div class="flex items-center gap-1.5">
              <Flame class="h-3.5 w-3.5 text-amber-500" />
              <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">号池养号孵化进度</h4>
            </div>
            <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="emit('navigate', 'warmup')">
              配置养号
            </button>
          </div>
          <div v-if="!warmupSummary || warmupSummary.total_runs === 0" class="py-8 text-center text-xs text-[var(--muted)]">
            开启定时养号与新号自动毕业后，将自动汇总每个账号的孵化次数
          </div>
          <div v-else class="space-y-3">
            <div class="flex items-center gap-6 rounded-[9px] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs tabular-nums">
              <div>
                <span class="text-[var(--muted)]">已养号覆盖 </span>
                <strong class="text-[var(--ink)]">{{ warmupSummary.warmed_accounts }}/{{ warmupSummary.total_accounts }}</strong>
              </div>
              <div>
                <span class="text-[var(--muted)]">累计成功 </span>
                <strong class="text-amber-600 dark:text-amber-400">{{ warmupSummary.total_runs }} 次</strong>
              </div>
              <div>
                <span class="text-[var(--muted)]">孵化率 </span>
                <strong class="text-emerald-600 dark:text-emerald-400">
                  {{ warmupSummary.total_accounts > 0 ? Math.round((warmupSummary.warmed_accounts / warmupSummary.total_accounts) * 100) : 0 }}%
                </strong>
              </div>
            </div>
            <div class="divide-y divide-[var(--line-subtle)]">
              <button
                v-for="acc in warmupSummary.top_accounts"
                :key="acc.id"
                type="button"
                class="-mx-2 flex w-[calc(100%+1rem)] cursor-pointer items-center justify-between gap-2 rounded-[7px] px-2 py-2 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
                :title="`点击在账号管理中定位 ${acc.phone || acc.label}`"
                @click="drillAccounts({ search: acc.phone || acc.label })"
              >
                <div class="flex min-w-0 items-center gap-1.5">
                  <span class="truncate font-medium text-[var(--ink)]">{{ acc.label }}</span>
                  <span v-for="t in (acc.tags || []).slice(0, 2)" :key="t" class="badge badge-gray !px-1.5 !py-0 !text-[10px]">#{{ t }}</span>
                </div>
                <span class="badge badge-amber shrink-0 !px-1.5 !py-0 !text-[10.5px] tabular-nums">养号 {{ acc.runs }} 次</span>
              </button>
            </div>
          </div>
        </div>
      </div>

      <!-- 操作分类明细（有数据时简洁展示） -->
      <div v-if="opBreakdown.length > 0" class="px-5 py-4">
        <div class="mb-2.5 text-[12px] font-semibold text-[var(--muted)]">操作分类成功率明细（近 {{ currentDays }} 天）</div>
        <div class="grid grid-cols-1 gap-x-6 gap-y-2.5 sm:grid-cols-2 lg:grid-cols-3">
          <div v-for="row in opBreakdown" :key="row.category" class="text-xs">
            <div class="flex items-center justify-between gap-2">
              <span class="font-medium text-[var(--ink)]">{{ row.category }}</span>
              <span class="tabular-nums text-[var(--muted)]">
                {{ row.succeeded }}/{{ row.total }}
                <strong class="ml-1 text-[var(--ink)]">{{ row.total > 0 ? Math.round((row.succeeded / row.total) * 100) : 0 }}%</strong>
              </span>
            </div>
            <div class="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-[var(--surface-alt)]">
              <div
                class="h-full rounded-full bg-[var(--accent)]"
                :style="{ width: `${row.total > 0 ? Math.round((row.succeeded / row.total) * 100) : 0}%` }"
              ></div>
            </div>
          </div>
        </div>
      </div>

      <!-- 账号角色矩阵近 7 日运营效能（配置了拉群专员 / 气氛活跃员 / 每日信息收集员时呈现） -->
      <div v-if="store.accountRoles.length > 0" class="p-5">
        <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <UserCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
            <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">账号角色矩阵近 7 日运营效能</h4>
            <span class="badge badge-blue !px-1.5 !py-0 !text-[10.5px] tabular-nums">
              定时值守 {{ scheduledRolesCount }}/{{ store.accountRoles.length }} 套
            </span>
            <button
              v-if="degradedRolesCount > 0"
              type="button"
              class="badge badge-red cursor-pointer !px-1.5 !py-0 !text-[10.5px]"
              title="点击直达角色矩阵排查异常/降级角色"
              @click="openRoleInMatrix(undefined, 'degraded')"
            >
              异常/降级 {{ degradedRolesCount }} 套
            </button>
            <button
              v-if="pendingRoleDraftsCount > 0"
              type="button"
              class="badge badge-amber cursor-pointer !px-1.5 !py-0 !text-[10.5px]"
              @click="store.rolesOpenDrafts = true; emit('navigate', 'roles')"
            >
              待审日报草稿 {{ pendingRoleDraftsCount }}
            </button>
          </div>
          <div class="flex items-center gap-3 text-[11.5px]">
            <button
              type="button"
              class="font-medium text-[var(--muted)] hover:text-[var(--ink)] hover:underline"
              @click="drillLogs({ quickPreset: 'roles', autoQuery: true })"
            >
              查看角色流水
            </button>
            <button
              type="button"
              class="font-medium text-[var(--accent)] hover:underline"
              @click="openRoleInMatrix()"
            >
              进入角色矩阵
            </button>
          </div>
        </div>
        <div class="mb-3 flex flex-wrap items-center gap-x-6 gap-y-1.5 rounded-[9px] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs tabular-nums">
          <div>
            <span class="text-[var(--muted)]">近 7 日执行 </span>
            <strong class="text-[var(--ink)]">{{ roleAnalytics?.total_runs ?? 0 }} 次</strong>
          </div>
          <div>
            <span class="text-[var(--muted)]">成功 / 失败 </span>
            <strong class="text-emerald-600 dark:text-emerald-400">{{ roleAnalytics?.total_succeeded ?? 0 }}</strong>
            <span class="text-[var(--muted)]"> / </span>
            <strong class="text-rose-600 dark:text-rose-400">{{ roleAnalytics?.total_failed ?? 0 }}</strong>
          </div>
          <div>
            <span class="text-[var(--muted)]">综合成功率 </span>
            <strong class="text-[var(--ink)]">{{ roleAnalytics?.success_rate_pct ?? 100 }}%</strong>
          </div>
        </div>
        <div class="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-3">
          <button
            v-for="r in rankedAccountRoles"
            :key="r.id"
            type="button"
            class="flex cursor-pointer items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] px-3 py-2 text-left text-xs transition hover:border-[var(--accent)]"
            @click="openRoleInMatrix(r.name)"
          >
            <div class="min-w-0">
              <div class="flex items-center gap-1.5">
                <span
                  class="h-1.5 w-1.5 shrink-0 rounded-full"
                  :class="r.enabled ? 'bg-emerald-500' : 'bg-zinc-400'"
                ></span>
                <span class="truncate font-medium text-[var(--ink)]">{{ r.name }}</span>
              </div>
              <div class="mt-0.5 flex flex-wrap items-center gap-1.5 text-[11px] text-[var(--muted)] tabular-nums">
                <span>{{ r.account_ids.length }} 号 · 近7日 {{ roleAnalytics?.per_role?.[r.id]?.runs_7d ?? 0 }} 次（{{ roleAnalytics?.per_role?.[r.id]?.success_rate_pct ?? 100 }}%）</span>
                <span
                  v-if="roleRiskBadge(r)"
                  class="badge !px-1 !py-0 !text-[9.5px]"
                  :class="roleRiskBadge(r)?.tone === 'red' ? 'badge-red' : 'badge-amber'"
                >
                  {{ roleRiskBadge(r)?.label }}
                </span>
              </div>
            </div>
            <span
              class="badge shrink-0 !px-1.5 !py-0 !text-[10px]"
              :class="accountRoleTypeMeta(r.role_type).badgeClass"
            >
              {{ accountRoleTypeMeta(r.role_type).label }}
            </span>
          </button>
        </div>
      </div>
    </div>

    <!-- ================================================================ -->
    <!-- Tab 4: 客服与自动回复（规则命中榜 + 团队工作量 + 多 Bot 矩阵）     -->
    <!-- ================================================================ -->
    <div v-else class="divide-y divide-[var(--line-subtle)]">
    <div class="grid grid-cols-1 divide-y divide-[var(--line-subtle)] lg:grid-cols-2 lg:divide-x lg:divide-y-0">
      <!-- 自动回复规则命中榜 -->
      <div class="p-5">
        <div class="mb-3 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <Bot class="h-3.5 w-3.5 text-emerald-500" />
            <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">自动回复规则命中榜</h4>
          </div>
          <button type="button" class="text-[11.5px] font-medium text-[var(--accent)] hover:underline" @click="emit('navigate', 'auto_reply')">
            管理规则
          </button>
        </div>
        <div v-if="topAutoReplyRules.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
          启动私聊或群聊自动回复后，各规则累计命中、AI 接管与群聊触发次数将在此排行
        </div>
        <div v-else class="divide-y divide-[var(--line-subtle)]">
          <button
            v-for="r in topAutoReplyRules"
            :key="r.id"
            type="button"
            class="-mx-2 block w-[calc(100%+1rem)] cursor-pointer rounded-[7px] px-2 py-2.5 text-left text-xs transition-colors hover:bg-[var(--surface-alt)]"
            :title="`点击直达自动回复规则库定位「${r.name}」`"
            @click="drillAutoReplyRule(r.name)"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span class="truncate font-medium text-[var(--ink)]">{{ r.name }}</span>
                <span v-if="!r.enabled" class="badge badge-gray !px-1.5 !py-0 !text-[10px]">停用</span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5 text-[11px] tabular-nums">
                <span v-if="r.ai_hit_count > 0" class="badge badge-blue !px-1.5 !py-0">AI {{ r.ai_hit_count }}</span>
                <span v-if="r.group_hit_count > 0" class="badge badge-amber !px-1.5 !py-0">群 {{ r.group_hit_count }}</span>
                <span class="font-semibold text-emerald-600 dark:text-emerald-400">命中 {{ r.hit_count }}</span>
              </div>
            </div>
            <div class="mt-1.5 flex items-center gap-2">
              <div class="h-1 flex-1 overflow-hidden rounded-full bg-[var(--surface-alt)]">
                <div
                  class="h-full rounded-full bg-emerald-500/80"
                  :style="{ width: `${Math.max(6, Math.round((r.hit_count / maxRuleHits) * 100))}%` }"
                ></div>
              </div>
              <span v-if="r.last_hit_at" class="shrink-0 text-[10.5px] text-[var(--muted)] tabular-nums">
                {{ r.last_hit_at.slice(5, 16) }}
              </span>
            </div>
          </button>
        </div>
      </div>

      <!-- 团队客服工作量 -->
      <div class="p-5">
        <div class="mb-3 flex items-center justify-between gap-2">
          <div class="flex items-center gap-1.5">
            <UserCheck class="h-3.5 w-3.5 text-[var(--accent)]" />
            <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">团队工作量</h4>
          </div>
          <span class="text-[11px] text-[var(--muted)]">近 {{ currentDays }} 天</span>
        </div>
        <div v-if="operatorWorkload.length === 0" class="py-8 text-center text-xs text-[var(--muted)]">
          收件箱认领跟进与人工回复将自动统计客服绩效
        </div>
        <div v-else class="divide-y divide-[var(--line-subtle)]">
          <button
            v-for="op in operatorWorkload.slice(0, 6)"
            :key="op.operator"
            type="button"
            class="-mx-2 flex w-[calc(100%+1rem)] items-center justify-between gap-2 rounded-[7px] px-2 py-2.5 text-left text-xs transition-colors"
            :class="!isSupportRole ? 'cursor-pointer hover:bg-[var(--surface-alt)]' : 'cursor-default'"
            :title="!isSupportRole ? `点击查看操作人 @${op.operator} 的历史审计流水` : ''"
            @click="!isSupportRole && drillLogs({ operator: op.operator, autoQuery: true })"
          >
            <div class="min-w-0">
              <div class="truncate font-medium text-[var(--ink)]">{{ op.operator }}</div>
              <div class="mt-0.5 text-[11px] text-[var(--muted)] tabular-nums">
                客服回复 <strong class="text-[var(--ink)]">{{ op.replies }}</strong> · 总操作 <strong class="text-[var(--ink)]">{{ op.total_ops }}</strong>
              </div>
            </div>
            <span class="badge badge-blue shrink-0 tabular-nums">跟进 {{ op.claimed_dialogs }}</span>
          </button>
        </div>
      </div>
    </div>

    <!-- 多 Bot 矩阵实时运行态与受众健康概览（仅管理员/运营且已接入 Bot 时呈现） -->
    <div v-if="!isSupportRole && botsSummary && botsSummary.total > 0" class="p-5">
      <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
        <div class="flex flex-wrap items-center gap-2">
          <Bot class="h-3.5 w-3.5 text-[var(--accent)]" />
          <h4 class="text-[13.5px] font-semibold text-[var(--ink)]">多 Bot 矩阵实时态势</h4>
          <span class="badge badge-blue !px-1.5 !py-0 !text-[10.5px] tabular-nums">
            托管中 {{ botsSummary.polling + (botsSummary.webhook_hosted || 0) }}/{{ botsSummary.total }}
          </span>
          <span
            v-if="(botsSummary.error_bots || 0) > 0"
            class="badge badge-red !px-1.5 !py-0 !text-[10.5px] tabular-nums"
          >
            {{ botsSummary.error_bots }} 个异常
          </span>
        </div>
        <button
          type="button"
          class="text-[11.5px] font-medium text-[var(--accent)] hover:underline"
          @click="emit('navigate', 'bots')"
        >
          进入 Bot 矩阵
        </button>
      </div>
      <div class="mb-3 flex flex-wrap items-center gap-x-6 gap-y-1.5 rounded-[9px] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs tabular-nums">
        <div>
          <span class="text-[var(--muted)]">长轮询 / Webhook </span>
          <strong class="text-[var(--ink)]">{{ botsSummary.polling }} / {{ botsSummary.webhook_hosted || 0 }}</strong>
        </div>
        <div>
          <span class="text-[var(--muted)]">活跃受众 </span>
          <strong class="text-emerald-600 dark:text-emerald-400">{{ botsSummary.active_subscribers ?? botsSummary.subscribers }}</strong>
          <span v-if="(botsSummary.blocked_subscribers || 0) > 0" class="ml-1 text-[11px] text-[var(--muted)]">
            (失效 {{ botsSummary.blocked_subscribers }})
          </span>
        </div>
        <div>
          <span class="text-[var(--muted)]">累计收发 </span>
          <strong class="text-[var(--ink)]">收 {{ botsSummary.total_received ?? 0 }} / 发 {{ botsSummary.total_sent ?? 0 }}</strong>
        </div>
      </div>
      <div
        v-if="botsSummary.top_bots && botsSummary.top_bots.length > 0"
        class="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-3"
      >
        <button
          v-for="b in botsSummary.top_bots"
          :key="b.id"
          type="button"
          class="flex cursor-pointer items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface)] px-3 py-2 text-left text-xs transition hover:border-[var(--accent)]"
          @click="store.botsPresetAction = { botId: b.id }; emit('navigate', 'bots')"
        >
          <div class="min-w-0">
            <div class="flex items-center gap-1.5">
              <span
                class="h-1.5 w-1.5 shrink-0 rounded-full"
                :class="b.status === '正常' ? 'bg-emerald-500' : 'bg-rose-500'"
              ></span>
              <span class="truncate font-medium text-[var(--ink)]">{{ b.label }}</span>
            </div>
            <div class="mt-0.5 text-[11px] text-[var(--muted)] tabular-nums">
              活跃 {{ b.active_subscribers }} · 收 {{ b.received_count }} / 发 {{ b.sent_count }}
            </div>
          </div>
          <span
            class="badge shrink-0 !px-1.5 !py-0 !text-[10px]"
            :class="b.mode === 'polling' ? 'badge-green' : b.mode === 'webhook' ? 'badge-blue' : 'badge-gray'"
          >
            {{ b.mode === 'polling' ? '长轮询' : b.mode === 'webhook' ? 'Webhook' : '待机' }}
          </span>
        </button>
      </div>
    </div>
    </div>
  </section>
</template>
