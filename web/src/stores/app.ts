/**
 * 控制台全局响应式状态仓库与 SSE 实时通道管理。
 *
 * - 统一托管登录态、主题模式、账号/任务/日志/模板/定时计划缓存及全局确认框与 Toast 提示；
 * - 启动时自动注册 HTTP `401` 未认证拦截器，会话失效时断开 SSE 并回到登录页；
 * - SSE 推送高频任务变更时通过 400ms 防抖合并刷新首页统计，断线重连后自动全量校准。
 */

import { reactive } from 'vue'
import { clearAllChatDrafts } from '../composables/useChatDrafts'
import { clearAllSessionDrafts } from '../composables/useSessionDraft'
import {
  ApiError,
  api,
  setUnauthorizedHandler,
  type AccountRecord,
  type AccountRoleBadge,
  type AccountRoleConflict,
  type AccountRoleProfile,
  type AccountRolesListResponse,
  type AppSettings,
  type AutoReplyRule,
  type DashboardData,
  type HotlistPlatformMeta,
  type LogEntry,
  type ManagedBotView,
  type MessageTemplate,
  type OmniInboxView,
  type PanelUser,
  type RoleDigestDraft,
  type RoleMatrixAnalytics7d,
  type RoleEngageWriteBlock,
  type RoleMembershipGap,
  type RoleOmniNotifyInboxOption,
  type RoleSourceHealthRecord,
  type ScheduledJob,
  type TargetPreset,
  type TaskItemRecord,
  type TaskRecord,
  type UserRole,
} from '../api/client'

export interface ToastItem {
  id: number
  type: 'info' | 'success' | 'error'
  text: string
}

export interface ConfirmOptions {
  title: string
  message: string
  confirmText?: string
  cancelText?: string
  danger?: boolean
}

export interface AccountsPresetFilter {
  status?:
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
  tag?: string
  proxyHost?: string
  search?: string
  sortBy?: 'default' | 'health_asc' | 'health_desc' | 'warmup_desc' | 'quota_desc'
  openProxyPool?: boolean
  proxyPoolSearch?: string
}

export interface LogsPresetFilter {
  quickPreset?: 'all' | 'errors' | 'mine' | 'audit' | 'bot' | 'roles' | 'nurture' | 'self_heal'
  operator?: string
  phone?: string
  search?: string
  autoQuery?: boolean
}

export interface GroupDirPresetFilter {
  search?: string
  scope?:
    | 'all'
    | 'postable'
    | 'overlap'
    | 'bound'
    | 'groups'
    | 'channels'
    | 'forum'
    | 'low_health'
    | 'write_blocked'
  tag?: string
}

export interface LeadsPresetFilter {
  tab?: 'scrape' | 'pool'
  status?: 'all' | import('../api/client').LeadCrmStatus
  search?: string
  tag?: string
}

let toastSeq = 0
const toastTimers = new Map<number, ReturnType<typeof setTimeout>>()
let sse: EventSource | null = null
let sseWasDisconnected = false
let lastSseAuthProbeAt = 0
let sseAuthProbeInFlight = false
let sseReconnectTimer: ReturnType<typeof setTimeout> | null = null
let sseReconnectAttempt = 0
let dashboardRefreshTimer: ReturnType<typeof setTimeout> | null = null
let accountRolesRefreshTimer: ReturnType<typeof setTimeout> | null = null
let omniRefreshTimer: ReturnType<typeof setTimeout> | null = null
let itemSubscribers = new Set<(item: TaskItemRecord) => void>()
let confirmResolver: ((ok: boolean) => void) | null = null

function isForbiddenError(err: unknown): boolean {
  return err instanceof ApiError && err.status === 403
}

function loadSavedTheme(): 'light' | 'dark' {
  try {
    return localStorage.getItem('tg_panel_theme') === 'dark' ? 'dark' : 'light'
  } catch {
    return 'light'
  }
}

export function applyTheme(theme: 'light' | 'dark') {
  store.theme = theme
  document.documentElement.classList.toggle('dark', theme === 'dark')
  try {
    localStorage.setItem('tg_panel_theme', theme)
  } catch {
    // ignore storage errors
  }
}

export function toggleTheme() {
  applyTheme(store.theme === 'dark' ? 'light' : 'dark')
}

export const store = reactive({
  authChecked: false,
  authenticated: false,
  workspaceReady: false,
  username: '' as string,
  role: 'admin' as UserRole,
  allowedTags: [] as string[],
  isDefaultPassword: false,
  defaultPasswordBannerDismissed: false,
  sseConnected: false,
  theme: loadSavedTheme(),

  accounts: [] as AccountRecord[],
  tasks: [] as TaskRecord[],
  logs: [] as LogEntry[],
  templates: [] as MessageTemplate[],
  presets: [] as TargetPreset[],
  schedules: [] as ScheduledJob[],
  autoReplyRules: [] as AutoReplyRule[],
  accountRoles: [] as AccountRoleProfile[],
  accountRolesMap: {} as Record<string, AccountRoleBadge[]>,
  runningRoleIds: [] as string[],
  roleInviteLedgerCounts: {} as Record<string, number>,
  roleDigestSeenCounts: {} as Record<string, number>,
  roleEngageMemoryCounts: {} as Record<string, number>,
  roleEngageWriteBlocks: {} as Record<string, RoleEngageWriteBlock[]>,
  roleMembershipGaps: {} as Record<string, RoleMembershipGap[]>,
  roleConflicts: [] as AccountRoleConflict[],
  omniInboxes: [] as OmniInboxView[],
  omniUnreadCount: 0,
  omniEventSeq: 0,
  roleSourceHealthMap: {} as Record<string, RoleSourceHealthRecord[]>,
  roleDigestDrafts: [] as RoleDigestDraft[],
  roleHotlistCatalog: [] as HotlistPlatformMeta[],
  roleOmniNotifyInboxes: [] as RoleOmniNotifyInboxOption[],
  roleAnalytics7d: null as RoleMatrixAnalytics7d | null,
  managedBots: [] as ManagedBotView[],
  panelUsers: [] as PanelUser[],
  settings: null as AppSettings | null,
  dashboard: null as DashboardData | null,
  dashboardDays: 7 as 7 | 14 | 30,
  dedup: { sent: 0, pending: 0, total: 0 },

  toasts: [] as ToastItem[],
  detailTaskId: null as string | null,
  historyAccountId: '' as string,
  /** 当由 ⌘K 命令面板触发「直达全号聚合收件箱」时置为 true，由收件箱侧边栏自动消费并切入聚合模式 */
  historyOpenInbox: false as boolean,
  /** 当由首页到期回访预警横幅触发直达时置为 true，由收件箱侧边栏自动消费并切至「待回访 + 等待最久优先」 */
  historyOpenFollowUp: false as boolean,
  /** 当由「线索 CRM」点击「私聊」跳转时携带目标 `@username`，由收件箱自动解析并直开对话窗 */
  historyResolveUsername: '' as string,
  /** 当由跨号/跨 Bot 防撞单预警点击跳转时携带 `(accountId, dialogId, username)`，直开指定账号的该客户会话 */
  historyJumpTarget: null as { accountId: string; dialogId: number; username?: string } | null,
  /** 由「线索采集」页一键带入「指定名单私发」的草稿目标列表 */
  directListDraftTargets: '' as string,
  directListDraftAccountIds: [] as string[],
  /** 由「拉群隐私受限救单」等流程一键带入「指定名单私发」的正文邀请话术草稿 */
  directListDraftText: '' as string,
  /** 若由「线索 CRM → 沉默待追单」一键带入，则自动在名单私发页开启受控二次追单模式 */
  directListDraftFollowup: false as boolean,
  /** 由「线索 CRM」一键带入「批量拉人进群」的 @用户名/手机号/UID 草稿列表 */
  inviteGroupDraftTargets: '' as string,
  /** 由「群组资产库」一键带入「批量拉人进群」的目标群组列表（@群用户名或群 ID） */
  inviteGroupDraftGroups: '' as string,
  /** 由「手机号转 TG UID / 账号管理 / 群组资产库」一键带入「批量拉人进群」时建议优先复用的操作账号 ID */
  inviteGroupDraftAccountIds: [] as string[],
  /** 由「账号管理」勾选批量账号一键带入「手机号转 TG UID」筛号的查号账号 ID */
  phoneResolveDraftAccountIds: [] as string[],
  /** 「筛号与拉群」工作台的一次性子标签/结果任务跳转指令 */
  phoneInviteOpenTab: '' as '' | 'resolve' | 'invite',
  phoneInviteTaskId: '' as string,
  /** 由「全渠道社媒客服」等模块一键带入「筛号与拉群 → 手机号转 TG UID」的手机号文本 */
  phoneResolveDraftPhones: '' as string,
  /** 由「运营驾驶舱 / ⌘K」跳转至「全渠道社媒客服」的一次性预置视图与筛选条件 */
  omniPresetFilter: null as {
    subTab?: 'inbox' | 'channels' | 'crm_macros'
    status?: 'open' | 'pending' | 'snoozed' | 'resolved' | 'all'
    scope?: 'all' | 'mine' | 'unassigned'
  } | null,
  /** 由「群组资产库」一键带入「批量群发」的防撞车目标列表 */
  broadcastDraftTargets: [] as import('../api/client').BroadcastTarget[],
  /** 由「账号角色 · 信息收集简报草稿箱」一键复用带入「批量群发」的正文与排版模式 */
  broadcastDraftText: '' as string,
  broadcastDraftParseMode: '' as '' | 'plain' | 'markdown' | 'html',
  /** 由「群组资产库」一键带入「线索采集」的群组列表 */
  leadScrapeDraftGroups: [] as import('../api/client').BroadcastTarget[],
  /** 由「群组资产库」一键带入「批量加群」的公开群链接文本（用于新号池镜像扩军） */
  joinGroupsDraftLinks: '' as string,
  /** 由「群组资产库」一键带入「频道搬运」的监听源或发布目标列表 */
  relayDraftSources: [] as import('../api/client').BroadcastTarget[],
  relayDraftTargets: [] as import('../api/client').BroadcastTarget[],
  /** 由「对话与收件箱」一键带入「批量群发（转发源帖）」与「养号 → 帖子氛围组」的帖子链接 */
  broadcastForwardDraftLink: '' as string,
  warmupEngageDraftLink: '' as string,
  /** ⌘K 命令面板直达子标签页的一次性跳转指令 */
  joinOpenTab: '' as '' | 'join' | 'invite',
  warmupOpenTab: '' as '' | 'warmup' | 'engage',
  autoReplyOpenTab: '' as '' | 'rules' | 'kb',
  settingsOpenTab: '' as '' | 'network' | 'ai_notify' | 'storage' | 'security' | 'monitor',
  tasksOpenSection: '' as '' | 'tasks' | 'schedules',
  tasksSchedSearch: '' as string,
  tasksSchedStatus: '' as '' | 'all' | 'enabled' | 'paused' | 'failed' | 'circuit_broken',
  /** 由「运营驾驶舱」点击标签健康/过密代理/风险号钻取到「账号管理」的一次性预置筛选条件 */
  accountsPresetFilter: null as AccountsPresetFilter | null,
  /** 由「运营驾驶舱」失败归因 / 团队工作量钻取到「审计日志」的一次性预置筛选条件 */
  logsPresetFilter: null as LogsPresetFilter | null,
  /** 由「运营驾驶舱」智能死群诊断钻取到「群组资产库」的一次性预置筛选条件 */
  groupDirPresetFilter: null as GroupDirPresetFilter | null,
  /** 由「运营驾驶舱」CRM 漏斗 / 来源群 ROI / 话术 A/B 榜钻取到「线索 CRM」的一次性预置筛选条件 */
  leadsPresetFilter: null as LeadsPresetFilter | null,
  /** 由「运营驾驶舱」自动回复命中榜钻取到「自动回复规则」的一次性搜索关键词 */
  autoReplyPresetSearch: '' as string,
  /** 由「任务详情弹窗」点击「载入表单编辑重发」的一次性任务参数载体 */
  taskEditLoad: null as {
    kind: import('../api/client').TaskKind
    name: string
    config: Record<string, any>
  } | null,
  /** 由「账号管理」勾选批量账号一键带入养号/改资料/加群/自动回复/私信发送号池的一次性账号 ID 载体 */
  preselectedAccounts: null as {
    target: 'warmup' | 'profile' | 'join' | 'auto_reply' | 'direct_list' | 'direct_batch'
    ids: string[]
  } | null,
  /** 由「账号管理」勾选批量账号一键带入「账号角色矩阵」新建角色的一次性账号 ID 载体 */
  rolesDraftAccountIds: [] as string[],
  /** 由「CRM 线索池」一键转交高意向线索给「账号角色矩阵 · 拉群专员」的一次性载体 */
  rolesDraftInvite: null as { targets: string[]; leadTag?: string } | null,
  /** 由「群组资产库」防撞车一键带入「账号角色矩阵 · 拉群专员 / 气氛活跃员 / 每日信息收集员」的目标群载体 */
  rolesDraftTargetGroups: null as {
    roleType: 'inviter' | 'engager' | 'collector'
    targets: import('../api/client').BroadcastTarget[]
  } | null,
  /** 由「运营驾驶舱」点击「立即审核日报草稿」直达「账号角色矩阵」并自动打开草稿箱弹窗 */
  rolesOpenDrafts: false as boolean,
  /** 由「任务详情弹窗」点击「直达所属角色」定位指定角色方案的一次性搜索词 */
  rolesPresetSearch: '' as string,
  /** 由「全站运维体检」点击「修复角色」直达「需关注 / 异常」角色列表的一次性状态筛选 */
  rolesPresetStatus: '' as '' | 'all' | 'scheduled' | 'degraded' | 'disabled',
  /** 由 ⌘K 或运维体检直达「自动回复 → 未命中私信盲区雷达」弹窗 */
  autoReplyOpenUnmatched: false as boolean,
  /** 由 ⌘K 或运维体检直达「频道搬运 → 监听源健康度与断更诊断」弹窗 */
  relayOpenSourceHealth: false as boolean,
  /** 由 ⌘K 直达「运营驾驶舱 → 全渠道经营复盘报告 & 毒代理风控溯源」弹窗 */
  dashboardOpenRiskReport: false as boolean,
  /** ⌘K 命令面板或跨渠道防撞单跳转直达指定托管 Bot / 会话的一次性指令 */
  botsPresetAction: null as {
    botId?: string
    chatId?: number
    openGlobalFeed?: boolean
    openMatrixAnalytics?: boolean
    openSubSearch?: boolean
    openChatInbox?: boolean
    chatInboxAllUnread?: boolean
  } | null,
  confirmDialog: null as ConfirmOptions | null,
})

// 模块加载时立即应用已保存的浅色/暗色主题，避免首屏闪烁
if (typeof document !== 'undefined') {
  document.documentElement.classList.toggle('dark', store.theme === 'dark')
}

/** 退出登录或会话失效时清空内存与 sessionStorage 中的全部敏感业务数据、草稿与弹窗状态，防止同浏览器切换低权限子账号时残留高权限缓存或旧请求回写。 */
export function clearSessionState() {
  refreshAllSeq += 1
  dashboardRefreshSeq += 1
  autoReplyRefreshSeq += 1
  panelUsersRefreshSeq += 1
  presetsRefreshSeq += 1
  schedulesRefreshSeq += 1
  templatesRefreshSeq += 1
  accountRolesRefreshSeq += 1
  sseWasDisconnected = false
  lastSseAuthProbeAt = 0
  sseAuthProbeInFlight = false
  sseReconnectAttempt = 0
  disconnectSse()
  clearAllChatDrafts()
  clearAllSessionDrafts()
  store.authenticated = false
  store.workspaceReady = false
  store.username = ''
  store.role = 'admin'
  store.allowedTags = []
  store.isDefaultPassword = false
  store.defaultPasswordBannerDismissed = false
  store.accounts = []
  store.tasks = []
  store.logs = []
  store.omniInboxes = []
  store.omniUnreadCount = 0
  store.templates = []
  store.presets = []
  store.schedules = []
  store.autoReplyRules = []
  store.accountRoles = []
  store.accountRolesMap = {}
  store.runningRoleIds = []
  store.roleInviteLedgerCounts = {}
  store.roleDigestSeenCounts = {}
  store.roleEngageMemoryCounts = {}
  store.roleEngageWriteBlocks = {}
  store.roleMembershipGaps = {}
  store.roleConflicts = []
  store.roleSourceHealthMap = {}
  store.roleDigestDrafts = []
  store.roleHotlistCatalog = []
  store.roleOmniNotifyInboxes = []
  store.roleAnalytics7d = null
  store.managedBots = []
  store.panelUsers = []
  store.settings = null
  store.dashboard = null
  store.dedup = { sent: 0, pending: 0, total: 0 }
  store.detailTaskId = null
  store.historyAccountId = ''
  store.historyOpenInbox = false
  store.historyOpenFollowUp = false
  store.historyResolveUsername = ''
  store.historyJumpTarget = null
  store.directListDraftTargets = ''
  store.directListDraftAccountIds = []
  store.directListDraftText = ''
  store.directListDraftFollowup = false
  store.inviteGroupDraftTargets = ''
  store.inviteGroupDraftGroups = ''
  store.inviteGroupDraftAccountIds = []
  store.phoneResolveDraftAccountIds = []
  store.phoneResolveDraftPhones = ''
  store.phoneInviteOpenTab = ''
  store.phoneInviteTaskId = ''
  store.omniPresetFilter = null
  store.broadcastDraftTargets = []
  store.broadcastDraftText = ''
  store.broadcastDraftParseMode = ''
  store.leadScrapeDraftGroups = []
  store.joinGroupsDraftLinks = ''
  store.relayDraftSources = []
  store.relayDraftTargets = []
  store.broadcastForwardDraftLink = ''
  store.warmupEngageDraftLink = ''
  store.joinOpenTab = ''
  store.warmupOpenTab = ''
  store.autoReplyOpenTab = ''
  store.settingsOpenTab = ''
  store.tasksOpenSection = ''
  store.tasksSchedSearch = ''
  store.tasksSchedStatus = ''
  store.accountsPresetFilter = null
  store.logsPresetFilter = null
  store.groupDirPresetFilter = null
  store.leadsPresetFilter = null
  store.autoReplyPresetSearch = ''
  store.taskEditLoad = null
  store.preselectedAccounts = null
  store.rolesDraftAccountIds = []
  store.rolesDraftInvite = null
  store.rolesDraftTargetGroups = null
  store.rolesOpenDrafts = false
  store.rolesPresetSearch = ''
  store.rolesPresetStatus = ''
  store.autoReplyOpenUnmatched = false
  store.relayOpenSourceHealth = false
  store.dashboardOpenRiskReport = false
  store.botsPresetAction = null
  if (confirmResolver) {
    confirmResolver(false)
    confirmResolver = null
  }
  store.confirmDialog = null
}

// 注册全局 401 拦截：防止并发请求失效时弹出重复提示，并立即清理弹窗、业务缓存与实时连接
let lastUnauthorizedToastAt = 0
setUnauthorizedHandler(() => {
  if (!store.authenticated) return
  clearSessionState()
  const now = Date.now()
  if (now - lastUnauthorizedToastAt > 3000) {
    lastUnauthorizedToastAt = now
    toast('登录会话已过期或已在他处改密，请重新登录', 'error')
  }
})

export function dismissToast(id: number) {
  const timer = toastTimers.get(id)
  if (timer) {
    clearTimeout(timer)
    toastTimers.delete(id)
  }
  const idx = store.toasts.findIndex((t) => t.id === id)
  if (idx !== -1) store.toasts.splice(idx, 1)
}

export function toast(text: string, type: 'info' | 'success' | 'error' = 'info') {
  const id = ++toastSeq
  while (store.toasts.length >= 4) {
    const evicted = store.toasts.shift()
    if (evicted) {
      const t = toastTimers.get(evicted.id)
      if (t) {
        clearTimeout(t)
        toastTimers.delete(evicted.id)
      }
    }
  }
  store.toasts.push({ id, type, text })
  const timer = setTimeout(() => {
    toastTimers.delete(id)
    const idx = store.toasts.findIndex((t) => t.id === id)
    if (idx !== -1) store.toasts.splice(idx, 1)
  }, 3600)
  toastTimers.set(id, timer)
}

export function askConfirm(opts: ConfirmOptions): Promise<boolean> {
  if (confirmResolver) {
    confirmResolver(false)
    confirmResolver = null
  }
  store.confirmDialog = opts
  return new Promise((resolve) => {
    confirmResolver = resolve
  })
}

export function resolveConfirm(ok: boolean) {
  const fn = confirmResolver
  confirmResolver = null
  store.confirmDialog = null
  if (fn) fn(ok)
}

export function onTaskItemEvent(cb: (item: TaskItemRecord) => void): () => void {
  itemSubscribers.add(cb)
  return () => itemSubscribers.delete(cb)
}

let refreshAllSeq = 0
let dashboardRefreshSeq = 0
let autoReplyRefreshSeq = 0
let panelUsersRefreshSeq = 0
let presetsRefreshSeq = 0
let schedulesRefreshSeq = 0
let templatesRefreshSeq = 0
let accountRolesRefreshSeq = 0

/** 并行拉取控制台核心业务数据，用于登录初始化、手动刷新与 SSE 断线重连校准（按角色自动容忍 403，且瞬时网络故障不会清空已有缓存）。 */
export async function refreshAll() {
  const seq = ++refreshAllSeq
  if (dashboardRefreshTimer) {
    clearTimeout(dashboardRefreshTimer)
    dashboardRefreshTimer = null
  }
  const dashSeq = ++dashboardRefreshSeq
  const isSupport = store.role === 'support'
  let dashboardErr: unknown = null
  const [
    accounts,
    tasks,
    logs,
    templates,
    presets,
    schedules,
    autoReplyRules,
    accountRolesRes,
    managedBots,
    omniInboxesRes,
    settings,
    dashboard,
    dedup,
  ] = await Promise.all([
    api.listAccounts().catch((e) => (isForbiddenError(e) ? ([] as AccountRecord[]) : null)),
    api.listTasks().catch((e) => (isForbiddenError(e) ? ([] as TaskRecord[]) : null)),
    isSupport
      ? Promise.resolve([] as LogEntry[])
      : api.listLogs(400).catch((e) => (isForbiddenError(e) ? ([] as LogEntry[]) : null)),
    api.listTemplates().catch((e) => (isForbiddenError(e) ? ([] as MessageTemplate[]) : null)),
    isSupport
      ? Promise.resolve([] as TargetPreset[])
      : api.listPresets().catch((e) => (isForbiddenError(e) ? ([] as TargetPreset[]) : null)),
    isSupport
      ? Promise.resolve([] as ScheduledJob[])
      : api.listSchedules().catch((e) => (isForbiddenError(e) ? ([] as ScheduledJob[]) : null)),
    api.listAutoReplyRules().catch((e) => (isForbiddenError(e) ? ([] as AutoReplyRule[]) : null)),
    isSupport
      ? Promise.resolve({
          roles: [],
          running_role_ids: [],
          account_roles_map: {},
          summary: { total: 0, inviter: 0, engager: 0, collector: 0, scheduled: 0 },
        } as AccountRolesListResponse)
      : api.listAccountRoles().catch((e) =>
          isForbiddenError(e)
            ? ({
                roles: [],
                running_role_ids: [],
                account_roles_map: {},
                summary: { total: 0, inviter: 0, engager: 0, collector: 0, scheduled: 0 },
              } as AccountRolesListResponse)
            : null,
        ),
    isSupport
      ? Promise.resolve([] as ManagedBotView[])
      : api
          .listBots()
          .then((r) => r.bots || [])
          .catch((e) => (isForbiddenError(e) ? ([] as ManagedBotView[]) : null)),
    api
      .listOmniInboxes()
      .catch((e) =>
        isForbiddenError(e) ? { inboxes: [] as OmniInboxView[], total_unread: 0, total_open: 0 } : null,
      ),
    api.getSettings().catch(() => null as AppSettings | null),
    api.dashboard(store.dashboardDays).catch((e) => {
      dashboardErr = e
      return null as DashboardData | null
    }),
    isSupport
      ? Promise.resolve({ sent: 0, pending: 0, total: 0 })
      : api
          .dedupStats()
          .catch((e) => (isForbiddenError(e) ? { sent: 0, pending: 0, total: 0 } : null)),
  ])
  if (seq !== refreshAllSeq || !store.authenticated) return
  if (accounts !== null) store.accounts = accounts
  if (tasks !== null) store.tasks = tasks
  if (logs !== null) store.logs = logs
  if (templates !== null) store.templates = templates
  if (presets !== null) store.presets = presets
  if (schedules !== null) store.schedules = schedules
  if (autoReplyRules !== null) store.autoReplyRules = autoReplyRules
  if (accountRolesRes !== null) {
    store.accountRoles = accountRolesRes.roles || []
    store.accountRolesMap = accountRolesRes.account_roles_map || {}
    store.runningRoleIds = accountRolesRes.running_role_ids || []
    store.roleInviteLedgerCounts = accountRolesRes.invite_ledger_counts || {}
    store.roleDigestSeenCounts = accountRolesRes.digest_seen_counts || {}
    store.roleEngageMemoryCounts = accountRolesRes.engage_memory_counts || {}
    store.roleEngageWriteBlocks = accountRolesRes.engage_write_blocks || {}
    store.roleMembershipGaps = accountRolesRes.membership_gaps || {}
    store.roleConflicts = accountRolesRes.conflicts || []
    store.roleSourceHealthMap = accountRolesRes.source_health_map || {}
    store.roleDigestDrafts = accountRolesRes.drafts || []
    store.roleHotlistCatalog = accountRolesRes.hotlist_catalog || []
    store.roleOmniNotifyInboxes = accountRolesRes.omni_notify_inboxes || []
    store.roleAnalytics7d = accountRolesRes.analytics_7d || null
  }
  if (managedBots !== null) store.managedBots = managedBots
  if (omniInboxesRes !== null) {
    store.omniInboxes = omniInboxesRes.inboxes || []
    store.omniUnreadCount = Number(omniInboxesRes.total_unread || 0)
  }
  if (settings) store.settings = settings
  if (dashSeq === dashboardRefreshSeq) {
    if (dashboard !== null) {
      store.dashboard = dashboard
      store.isDefaultPassword = dashboard.is_default_password
    }
    if (dedup !== null) store.dedup = dedup
  }
  if (store.role === 'admin') {
    api
      .listUsers()
      .then((u) => {
        if (seq === refreshAllSeq && store.authenticated) {
          store.panelUsers = u
        }
      })
      .catch(() => {})
  } else {
    store.panelUsers = []
  }
  if (dashboardErr !== null) {
    throw dashboardErr
  }
}

export async function refreshAutoReplyRules() {
  const baseSeq = refreshAllSeq
  const seq = ++autoReplyRefreshSeq
  const next = await api.listAutoReplyRules().catch(() => null)
  if (next && seq === autoReplyRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.autoReplyRules = next
  }
}

export async function refreshPanelUsers() {
  if (store.role !== 'admin') {
    store.panelUsers = []
    return
  }
  const baseSeq = refreshAllSeq
  const seq = ++panelUsersRefreshSeq
  const next = await api.listUsers().catch(() => null)
  if (next && seq === panelUsersRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.panelUsers = next
  }
}

export async function refreshPresets() {
  const baseSeq = refreshAllSeq
  const seq = ++presetsRefreshSeq
  const next = await api.listPresets()
  if (seq === presetsRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.presets = next
  }
}

export async function refreshSchedules() {
  const baseSeq = refreshAllSeq
  const seq = ++schedulesRefreshSeq
  const next = await api.listSchedules()
  if (seq === schedulesRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.schedules = next
  }
}

export async function refreshTemplates() {
  const baseSeq = refreshAllSeq
  const seq = ++templatesRefreshSeq
  const next = await api.listTemplates()
  if (seq === templatesRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.templates = next
  }
}

export async function refreshAccountRoles() {
  if (store.role === 'support') {
    store.accountRoles = []
    store.accountRolesMap = {}
    store.runningRoleIds = []
    store.roleInviteLedgerCounts = {}
    store.roleDigestSeenCounts = {}
    store.roleEngageMemoryCounts = {}
    store.roleEngageWriteBlocks = {}
    store.roleMembershipGaps = {}
    store.roleConflicts = []
    store.roleSourceHealthMap = {}
    store.roleDigestDrafts = []
    store.roleHotlistCatalog = []
    store.roleOmniNotifyInboxes = []
    store.roleAnalytics7d = null
    return
  }
  const baseSeq = refreshAllSeq
  const seq = ++accountRolesRefreshSeq
  const next = await api.listAccountRoles().catch(() => null)
  if (next && seq === accountRolesRefreshSeq && baseSeq === refreshAllSeq && store.authenticated) {
    store.accountRoles = next.roles || []
    store.accountRolesMap = next.account_roles_map || {}
    store.runningRoleIds = next.running_role_ids || []
    store.roleInviteLedgerCounts = next.invite_ledger_counts || {}
    store.roleDigestSeenCounts = next.digest_seen_counts || {}
    store.roleEngageMemoryCounts = next.engage_memory_counts || {}
    store.roleEngageWriteBlocks = next.engage_write_blocks || {}
    store.roleMembershipGaps = next.membership_gaps || {}
    store.roleConflicts = next.conflicts || []
    store.roleSourceHealthMap = next.source_health_map || {}
    store.roleDigestDrafts = next.drafts || []
    store.roleHotlistCatalog = next.hotlist_catalog || []
    store.roleOmniNotifyInboxes = next.omni_notify_inboxes || []
    store.roleAnalytics7d = next.analytics_7d || null
  }
}

export async function refreshDashboard(days?: 7 | 14 | 30, throwOnError = false) {
  const prevDays = store.dashboardDays
  if (days) store.dashboardDays = days
  const seq = ++dashboardRefreshSeq
  const isSupport = store.role === 'support'
  try {
    const [d, dedup] = await Promise.all([
      api.dashboard(store.dashboardDays),
      isSupport
        ? Promise.resolve({ sent: 0, pending: 0, total: 0 })
        : api.dedupStats().catch(() => store.dedup),
    ])
    if (seq !== dashboardRefreshSeq || !store.authenticated) return
    store.dashboard = d
    store.dedup = dedup
  } catch (err) {
    if (days && seq === dashboardRefreshSeq) {
      const loadedDays = store.dashboard?.days
      store.dashboardDays =
        loadedDays === 7 || loadedDays === 14 || loadedDays === 30 ? loadedDays : prevDays
    }
    if (throwOnError) throw err
  }
}

function scheduleRefreshDashboard() {
  if (dashboardRefreshTimer) clearTimeout(dashboardRefreshTimer)
  dashboardRefreshTimer = setTimeout(() => {
    dashboardRefreshTimer = null
    refreshDashboard()
  }, 1200)
}

function scheduleRefreshAccountRoles() {
  if (store.role === 'support') return
  if (accountRolesRefreshTimer) clearTimeout(accountRolesRefreshTimer)
  accountRolesRefreshTimer = setTimeout(() => {
    accountRolesRefreshTimer = null
    refreshAccountRoles().catch(() => {})
  }, 800)
}

function scheduleSseReconnect() {
  if (sseReconnectTimer || !store.authenticated || sse) return
  const delay = Math.min(30_000, 1500 * Math.pow(2, Math.min(sseReconnectAttempt, 4)))
  sseReconnectAttempt += 1
  sseReconnectTimer = setTimeout(() => {
    sseReconnectTimer = null
    if (store.authenticated && !sse) {
      connectSse()
    }
  }, delay)
}

/** 建立服务端 SSE 事件流连接，实时同步任务进度、明细变更、账号状态与操作日志。 */
export function connectSse() {
  disconnectSse()
  const es = new EventSource('/api/events', { withCredentials: true })
  sse = es
  es.onopen = () => {
    if (es !== sse) return
    const reconnected = sseWasDisconnected
    sseWasDisconnected = false
    sseReconnectAttempt = 0
    store.sseConnected = true
    if (reconnected && store.authenticated) {
      refreshAll().catch(() => {})
    }
  }
  es.onerror = () => {
    if (es !== sse) return
    sseWasDisconnected = true
    store.sseConnected = false
    const isClosed = es.readyState === EventSource.CLOSED
    if (isClosed) {
      es.close()
      sse = null
    }
    // EventSource 无法直接读取 HTTP 401/502 状态码；CLOSED（例如反代 502/503 或 401 永久终止）时立即探测鉴权并按退避重建，避免通道永久失活
    const now = Date.now()
    if (store.authenticated && !sseAuthProbeInFlight && (isClosed || now - lastSseAuthProbeAt > 8000)) {
      lastSseAuthProbeAt = now
      sseAuthProbeInFlight = true
      const probeSeq = refreshAllSeq
      api
        .me()
        .then((me) => {
          if (probeSeq !== refreshAllSeq || !store.authenticated) return
          if (!me.authenticated) {
            clearSessionState()
            toast('登录会话已过期或已在他处改密，请重新登录', 'error')
          } else {
            store.role = me.role || 'admin'
            store.allowedTags = Array.isArray(me.allowed_tags) ? me.allowed_tags : []
            store.isDefaultPassword = me.is_default_password
            if (isClosed && !sse) {
              scheduleSseReconnect()
            }
          }
        })
        .catch(() => {
          if (isClosed && probeSeq === refreshAllSeq && store.authenticated && !sse) {
            scheduleSseReconnect()
          }
        })
        .finally(() => {
          sseAuthProbeInFlight = false
        })
    } else if (isClosed && store.authenticated && !sse) {
      scheduleSseReconnect()
    }
  }
  es.onmessage = (ev) => {
    if (es !== sse || !store.authenticated) return
    try {
      const msg = JSON.parse(ev.data)
      if (!msg?.event) return
      switch (msg.event) {
        case 'task_updated': {
          const rec: TaskRecord = msg.data
          const idx = store.tasks.findIndex((t) => t.id === rec.id)
          let statsChanged = true
          let statusChanged = true
          if (idx >= 0) {
            const prev = store.tasks[idx]
            statusChanged = prev.status !== rec.status
            statsChanged =
              statusChanged ||
              prev.processed !== rec.processed ||
              prev.succeeded !== rec.succeeded ||
              prev.failed !== rec.failed ||
              prev.skipped !== rec.skipped
            store.tasks[idx] = rec
          } else {
            store.tasks.unshift(rec)
          }
          if (statsChanged) {
            scheduleRefreshDashboard()
          }
          if (
            statusChanged &&
            (rec.kind === 'role_engage' ||
              rec.kind === 'role_digest' ||
              Boolean(rec.config?.role_id))
          ) {
            scheduleRefreshAccountRoles()
          }
          break
        }
        case 'task_countdown': {
          const { id, countdown } = msg.data as { id: string; countdown: string }
          const target = store.tasks.find((t) => t.id === id)
          if (target) {
            target.countdown = countdown
          }
          break
        }
        case 'task_deleted': {
          const id: string = msg.data.id
          store.tasks = store.tasks.filter((t) => t.id !== id)
          if (store.detailTaskId === id) store.detailTaskId = null
          scheduleRefreshDashboard()
          break
        }
        case 'task_item_updated': {
          const item: TaskItemRecord = msg.data
          itemSubscribers.forEach((cb) => cb(item))
          break
        }
        case 'account_updated': {
          const acc: AccountRecord = msg.data
          const idx = store.accounts.findIndex((a) => a.id === acc.id)
          if (idx >= 0) {
            // SSE AccountUpdated 不含 listAccounts 拼装的 warmup_runs 字段，原位合并防止清空累计养号次数
            store.accounts[idx] = {
              ...acc,
              warmup_runs: acc.warmup_runs ?? store.accounts[idx].warmup_runs,
            }
          } else {
            store.accounts.unshift(acc)
          }
          scheduleRefreshDashboard()
          break
        }
        case 'account_deleted': {
          const id: string = msg.data.id
          store.accounts = store.accounts.filter((a) => a.id !== id)
          // 若当前聊天窗口选中的正是被删账号，立即重置选中状态避免继续发 404 请求
          if (store.historyAccountId === id) {
            store.historyAccountId = ''
          }
          if (store.role !== 'support') {
            refreshAccountRoles().catch(() => {})
          }
          scheduleRefreshDashboard()
          break
        }
        case 'log_added': {
          const entry: LogEntry = msg.data
          if (!store.logs.some((l) => l.id === entry.id)) {
            store.logs.unshift(entry)
            if (store.logs.length > 1000) store.logs.pop()
          }
          break
        }
        case 'omni_updated': {
          store.omniEventSeq += 1
          if (omniRefreshTimer) clearTimeout(omniRefreshTimer)
          omniRefreshTimer = setTimeout(() => {
            omniRefreshTimer = null
            if (!store.authenticated) return
            api
              .listOmniInboxes()
              .then((res) => {
                if (store.authenticated) {
                  store.omniInboxes = res.inboxes || []
                  store.omniUnreadCount = Number(res.total_unread || 0)
                }
              })
              .catch(() => {})
          }, 350)
          break
        }
      }
    } catch {
      // ignore parse errors
    }
  }
}

/** 主动关闭 SSE 连接并清理待执行的统计防抖与断线重连定时器。 */
export function disconnectSse() {
  if (dashboardRefreshTimer) {
    clearTimeout(dashboardRefreshTimer)
    dashboardRefreshTimer = null
  }
  if (accountRolesRefreshTimer) {
    clearTimeout(accountRolesRefreshTimer)
    accountRolesRefreshTimer = null
  }
  if (omniRefreshTimer) {
    clearTimeout(omniRefreshTimer)
    omniRefreshTimer = null
  }
  if (sseReconnectTimer) {
    clearTimeout(sseReconnectTimer)
    sseReconnectTimer = null
  }
  if (sse) {
    sse.close()
    sse = null
  }
  store.sseConnected = false
}
