<script setup lang="ts">
/**
 * Asp 电报多账号运营控制台根组件。
 *
 * 负责全局登录态引导、5 大语义分组可折叠侧栏、磨砂悬浮顶栏、Hash 路由切换、
 * 全局快捷键（⌘K / Esc）、悬浮 Toast 通知及各业务视图按需懒加载。
 */
import { computed, defineAsyncComponent, onBeforeUnmount, onMounted, ref, watch } from 'vue'
import {
  Activity,
  AlertTriangle,
  Bot,
  CheckCircle2,
  Crosshair,
  FileText,
  Flame,
  FolderKanban,
  Globe,
  History,
  Home,
  Inbox,
  ListChecks,
  LogOut,
  Menu,
  MessageSquare,
  Moon,
  PanelLeftClose,
  PanelLeftOpen,
  Phone,
  Radio,
  RefreshCw,
  Repeat,
  Search,
  Send,
  Settings,
  ShieldAlert,
  Square,
  Sun,
  UserCheck,
  UserCog,
  UserMinus,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import { api, roleLabel, type UserRole } from './api/client'
import { hasActiveEscapeHandler } from './composables/useEscapeKey'
import ConfirmDialog from './components/ConfirmDialog.vue'
import TaskDetailModal from './components/TaskDetailModal.vue'
import AspLogoMark from './components/layout/AspLogoMark.vue'
import CommandPalette from './components/layout/CommandPalette.vue'
import LoginBoard from './components/layout/LoginBoard.vue'
import {
  askConfirm,
  clearSessionState,
  connectSse,
  disconnectSse,
  dismissToast,
  refreshAll,
  resolveConfirm,
  store,
  toast,
  toggleTheme,
} from './stores/app'
import DashboardView from './views/DashboardView.vue'

// 除首页外的所有业务视图按需懒加载，缩短首屏解析与渲染耗时
const AccountsView = defineAsyncComponent(() => import('./views/AccountsView.vue'))
const AccountRolesView = defineAsyncComponent(() => import('./views/AccountRolesView.vue'))
const AutoReplyView = defineAsyncComponent(() => import('./views/AutoReplyView.vue'))
const BotsView = defineAsyncComponent(() => import('./views/BotsView.vue'))
const BroadcastView = defineAsyncComponent(() => import('./views/BroadcastView.vue'))
const ChannelRelayView = defineAsyncComponent(() => import('./views/ChannelRelayView.vue'))
const DirectView = defineAsyncComponent(() => import('./views/DirectView.vue'))
const GroupDirectoryView = defineAsyncComponent(() => import('./views/GroupDirectoryView.vue'))
const HistoryView = defineAsyncComponent(() => import('./views/HistoryView.vue'))
const OmnichannelView = defineAsyncComponent(() => import('./views/OmnichannelView.vue'))
const PhoneInviteView = defineAsyncComponent(() => import('./views/PhoneInviteView.vue'))
const JoinGroupsView = defineAsyncComponent(() => import('./views/JoinGroupsView.vue'))
const LeadScrapeView = defineAsyncComponent(() => import('./views/LeadScrapeView.vue'))
const LeaveGroupsView = defineAsyncComponent(() => import('./views/LeaveGroupsView.vue'))
const LogsView = defineAsyncComponent(() => import('./views/LogsView.vue'))
const ProfileView = defineAsyncComponent(() => import('./views/ProfileView.vue'))
const SettingsView = defineAsyncComponent(() => import('./views/SettingsView.vue'))
const TasksRecoveryView = defineAsyncComponent(() => import('./views/TasksRecoveryView.vue'))
const WarmupView = defineAsyncComponent(() => import('./views/WarmupView.vue'))

interface NavItem {
  key: string
  label: string
  subtitle: string
  icon: any
  roles?: UserRole[]
}

interface NavGroup {
  title: string
  items: NavItem[]
}

function readInitialRail(): boolean {
  try {
    return localStorage.getItem('tg_panel_rail') === '1'
  } catch {
    return false
  }
}

const activeTab = ref('dashboard')
const railCollapsed = ref(readInitialRail())
const mobileDrawerOpen = ref(false)
const refreshing = ref(false)
const stoppingAll = ref(false)
const loggingOut = ref(false)
const paletteOpen = ref(false)

/** 重组为 5 个清晰业务域，避免长列表视觉拥挤。 */
const allNavGroups: NavGroup[] = [
  {
    title: '总览',
    items: [
      {
        key: 'dashboard',
        label: '运营驾驶舱',
        subtitle: '全局运行态、转化漏斗、代理池健康度与 7/14/30 日深度报表',
        icon: Home,
        roles: ['admin', 'operator', 'support'],
      },
    ],
  },
  {
    title: '账号资产',
    items: [
      {
        key: 'accounts',
        label: '账号管理',
        subtitle: '协议号 / tdata / 扫码登录、标签分组、代理池与批量安全加固',
        icon: Users,
        roles: ['admin', 'operator'],
      },
      {
        key: 'roles',
        label: '账号角色',
        subtitle: '按职责分配拉群专员、气氛活跃员与每日信息收集员，支持 AI 日报与每日定时执行',
        icon: UserCheck,
        roles: ['admin', 'operator'],
      },
      {
        key: 'bots',
        label: 'Bot 矩阵管理',
        subtitle: '多 Telegram Bot 托管、命令菜单、Webhook、7×24 自动回复与订阅者广播',
        icon: Bot,
        roles: ['admin', 'operator'],
      },
      {
        key: 'profile',
        label: '批量改资料',
        subtitle: '统一或轮询素材池更新姓名、简介、头像与随机用户名查重',
        icon: UserCog,
        roles: ['admin', 'operator'],
      },
      {
        key: 'warmup',
        label: '自动养号',
        subtitle: '浏览频道、概率点赞、池内账号互聊（P2P）与每日定时保活',
        icon: Flame,
        roles: ['admin', 'operator'],
      },
    ],
  },
  {
    title: '私域客服',
    items: [
      {
        key: 'history',
        label: '聚合收件箱',
        subtitle: '跨账号实时聚合未读、777000 验证码提取、多语翻译与 AI 拟稿回复',
        icon: Inbox,
        roles: ['admin', 'operator', 'support'],
      },
      {
        key: 'omnichannel',
        label: '全渠道社媒',
        subtitle: 'Chatwoot 风格社媒矩阵（WhatsApp/Messenger/Instagram/LINE/TikTok/X/企微/QQ/官网组件/API）统一收件箱与快捷宏',
        icon: Globe,
        roles: ['admin', 'operator', 'support'],
      },
      {
        key: 'auto_reply',
        label: 'AI 自动回复',
        subtitle: '大模型上下文拟人回复、静态兜底话术、值守时段与高意向告警',
        icon: Bot,
        roles: ['admin', 'operator', 'support'],
      },
    ],
  },
  {
    title: '群组与内容',
    items: [
      {
        key: 'group_directory',
        label: '群组资产库',
        subtitle: '跨账号群覆盖查重、发言权限与成功率分层、群标签治理与防撞车一键建群发',
        icon: FolderKanban,
        roles: ['admin', 'operator'],
      },
      {
        key: 'join',
        label: '批量加群',
        subtitle: '链接批量预检验活、公开/私有/文件夹加群、定时渐进加群与自动静音归档',
        icon: UserPlus,
        roles: ['admin', 'operator'],
      },
      {
        key: 'broadcast',
        label: '批量群发',
        subtitle: '多轮群发、视频/文件附件、AI 防重变体、覆盖式发新删旧与失败自动退群',
        icon: Send,
        roles: ['admin', 'operator'],
      },
      {
        key: 'channel_relay',
        label: '频道搬运',
        subtitle: '7×24 监听源频道/源群新帖，支持无痕转发、外链剥离、品牌替换与 AI 自动洗稿',
        icon: Repeat,
        roles: ['admin', 'operator'],
      },
      {
        key: 'leave',
        label: '批量退群',
        subtitle: '按随机间隔批量退出无用群组或频道，内置群主保护防误删',
        icon: UserMinus,
        roles: ['admin', 'operator'],
      },
    ],
  },
  {
    title: '线索与私信',
    items: [
      {
        key: 'phone_invite',
        label: '筛号与拉群',
        subtitle: '批量国际手机号转 TG UID 筛号，以及支持 @用户名/+手机号/UID 与多群轮询的批量拉人进群',
        icon: Phone,
        roles: ['admin', 'operator'],
      },
      {
        key: 'leads',
        label: '线索 CRM',
        subtitle: '多群活跃成员采集、外部名单导入建档、转化漏斗与一键带入私发',
        icon: Crosshair,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_list',
        label: '名单私发',
        subtitle: '指定 @用户名或 ID 名单批量私发，支持多号轮询与永久防重',
        icon: ListChecks,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_batch',
        label: '批量单发',
        subtitle: '流式读取群可见成员并逐条私发，支持读写账号分离',
        icon: MessageSquare,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_watch',
        label: '检测私发',
        subtitle: '持续监听群聊活跃发言者并自动入池或私信触达，跨任务去重',
        icon: Radio,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_keyword',
        label: '关键词监听',
        subtitle: '按关键词/正则捕获高意向群发言者，支持纯入池不骚扰模式',
        icon: Activity,
        roles: ['admin', 'operator'],
      },
    ],
  },
  {
    title: '系统运维',
    items: [
      {
        key: 'tasks',
        label: '定时与恢复',
        subtitle: '定时计划管理、在线编辑与试跑、任务断点续跑与仅重跑失败项',
        icon: History,
        roles: ['admin', 'operator'],
      },
      {
        key: 'logs',
        label: '审计日志',
        subtitle: '全操作审计流水、操作人追踪、多维筛选与 CSV / JSON 导出',
        icon: FileText,
        roles: ['admin', 'operator'],
      },
      {
        key: 'settings',
        label: '系统设置',
        subtitle: 'AI 大模型与翻译引擎、全局代理、MySQL 迁移、定时备份与 RBAC 团队',
        icon: Settings,
        roles: ['admin', 'operator', 'support'],
      },
    ],
  },
]

const navGroups = computed<NavGroup[]>(() =>
  allNavGroups
    .map((g) => ({
      title: g.title,
      items: g.items.filter((it) => !it.roles || it.roles.includes(store.role)),
    }))
    .filter((g) => g.items.length > 0),
)

const flatNav = computed(() => navGroups.value.flatMap((g) => g.items))
const validTabs = computed(() => new Set(flatNav.value.map((i) => i.key)))

watch(validTabs, (tabs) => {
  if (!tabs.has(activeTab.value)) {
    activeTab.value = 'dashboard'
    if (window.location.hash !== '#/dashboard') {
      window.history.replaceState(null, '', '#/dashboard')
    }
  }
})

watch(
  () => store.authenticated,
  (ok) => {
    if (!ok) {
      mobileDrawerOpen.value = false
      paletteOpen.value = false
    }
  },
)

const currentNav = computed(() => flatNav.value.find((i) => i.key === activeTab.value) || flatNav.value[0])
const currentGroupTitle = computed(
  () => navGroups.value.find((g) => g.items.some((i) => i.key === activeTab.value))?.title || '工作台',
)
const runningCount = computed(
  () => store.tasks.filter((t) => ['执行中', '正在停止'].includes(t.status)).length,
)
const canStopAll = computed(
  () => store.role === 'admin' || store.role === 'operator',
)
const dueFollowUpsCount = computed(() => store.dashboard?.due_follow_ups || 0)
const pendingRoleDraftsCount = computed(
  () => (store.roleDigestDrafts || []).filter((d) => d.status === 'pending').length,
)
const botInboxUnreadCount = computed(
  () => store.dashboard?.bots_summary?.inbox_unread_count || 0,
)

function readTabFromHash(): string {
  const raw = window.location.hash.replace(/^#\/?/, '').trim()
  return validTabs.value.has(raw) ? raw : 'dashboard'
}

function selectTab(key: string) {
  const next = validTabs.value.has(key) ? key : 'dashboard'
  activeTab.value = next
  mobileDrawerOpen.value = false
  const targetHash = `#/${next}`
  if (window.location.hash !== targetHash) {
    window.history.replaceState(null, '', targetHash)
  }
}

function toggleRail() {
  railCollapsed.value = !railCollapsed.value
  try {
    localStorage.setItem('tg_panel_rail', railCollapsed.value ? '1' : '0')
  } catch {
    // ignore
  }
}

function onHashChange() {
  activeTab.value = readTabFromHash()
}

async function bootstrapAuth() {
  try {
    const me = await api.me()
    store.authenticated = me.authenticated
    store.username = me.username || ''
    store.role = me.role || 'admin'
    store.allowedTags = Array.isArray(me.allowed_tags) ? me.allowed_tags : []
    store.isDefaultPassword = me.is_default_password
    if (me.authenticated) {
      if (!validTabs.value.has(activeTab.value)) {
        activeTab.value = 'dashboard'
      }
      try {
        await refreshAll()
      } catch {
        toast('初始化数据同步失败，请点击右上角「同步」重试', 'error')
      }
      if (store.authenticated) {
        store.workspaceReady = true
        connectSse()
      }
    }
  } catch (e: any) {
    toast(e?.message || '无法连接 Asp 服务端，请检查服务状态后刷新重试', 'error')
  } finally {
    store.authChecked = true
  }
}

async function doLogout() {
  if (loggingOut.value) return
  loggingOut.value = true
  try {
    await api.logout().catch(() => {})
    clearSessionState()
  } finally {
    loggingOut.value = false
  }
}

async function handleRefresh() {
  if (refreshing.value) return
  refreshing.value = true
  try {
    await refreshAll()
    toast('已同步最新运行态', 'info')
  } catch (e: any) {
    toast(e?.message || '刷新失败', 'error')
  } finally {
    refreshing.value = false
  }
}

async function stopAll() {
  if (stoppingAll.value) return
  const scopeHint =
    store.role !== 'admin' && store.allowedTags.length > 0
      ? '（仅影响当前授权标签分组内的任务）'
      : ''
  stoppingAll.value = true
  try {
    const ok = await askConfirm({
      title: '停止全部运行中任务',
      message: `确定向当前 ${runningCount.value} 个运行中的任务发送停止信号${scopeHint}？系统将等待当前请求结束并安全保存断点。`,
      confirmText: '确认全部停止',
      danger: true,
    })
    if (!ok) return
    const res = await api.stopAllTasks()
    toast(`正在停止 ${res.stopping} 个任务`, 'info')
  } catch (e: any) {
    toast(e?.message || '停止全部任务失败', 'error')
  } finally {
    stoppingAll.value = false
  }
}

function onGlobalKeydown(e: KeyboardEvent) {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
    if (!store.authenticated || store.confirmDialog) return
    e.preventDefault()
    paletteOpen.value = !paletteOpen.value
    return
  }
  if (e.key === 'Escape') {
    if (e.defaultPrevented || e.isComposing) return
    if (store.confirmDialog) {
      e.preventDefault()
      resolveConfirm(false)
    } else if (paletteOpen.value) {
      e.preventDefault()
      paletteOpen.value = false
    } else if (mobileDrawerOpen.value && !hasActiveEscapeHandler()) {
      e.preventDefault()
      mobileDrawerOpen.value = false
    }
  }
}

onMounted(() => {
  activeTab.value = readTabFromHash()
  window.addEventListener('hashchange', onHashChange)
  window.addEventListener('keydown', onGlobalKeydown)
  bootstrapAuth()
})
onBeforeUnmount(() => {
  window.removeEventListener('hashchange', onHashChange)
  window.removeEventListener('keydown', onGlobalKeydown)
  disconnectSse()
})
</script>

<template>
  <!-- 悬浮通知堆栈（置于顶栏下方，点击单条通知可立即关闭避免短时遮挡操作按钮） -->
  <div class="pointer-events-none fixed right-4 top-[78px] z-[80] flex max-w-sm flex-col gap-2">
    <div
      v-for="t in store.toasts"
      :key="t.id"
      role="status"
      title="点击立即关闭提示"
      class="group pointer-events-auto flex cursor-pointer items-center gap-2.5 rounded-[12px] border px-4 py-2.5 text-[12.5px] font-medium shadow-[var(--shadow-float)] backdrop-blur-md transition-opacity hover:opacity-95"
      :class="{
        'border-emerald-400/30 bg-[#0c6b58]/95 text-white': t.type === 'success',
        'border-rose-400/30 bg-[#b82331]/95 text-white': t.type === 'error',
        'border-white/10 bg-[var(--ink-field)]/95 text-[var(--ink-field-text)]': t.type === 'info',
      }"
      @click="dismissToast(t.id)"
    >
      <CheckCircle2 v-if="t.type === 'success'" class="h-4 w-4 shrink-0" />
      <ShieldAlert v-else-if="t.type === 'error'" class="h-4 w-4 shrink-0" />
      <span class="min-w-0 flex-1">{{ t.text }}</span>
      <button
        type="button"
        aria-label="关闭通知"
        class="ml-1 shrink-0 rounded p-0.5 opacity-65 transition-opacity hover:opacity-100"
        @click.stop="dismissToast(t.id)"
      >
        <X class="h-3.5 w-3.5" />
      </button>
    </div>
  </div>

  <!-- 启动鉴权探测态 -->
  <div v-if="!store.authChecked" class="flex min-h-dvh items-center justify-center p-4">
    <div class="bezel-outer">
      <div class="bezel-inner flex items-center gap-3 px-6 py-4 text-sm font-medium text-[var(--ink)]">
        <AspLogoMark size="sm" />
        <span class="h-2 w-2 animate-pulse rounded-full bg-[var(--accent)]"></span>
        正在连接 Asp 服务端…
      </div>
    </div>
  </div>

  <!-- 管理员与团队登录屏（等待首屏 refreshAll 完成后再切换主工作台，确保业务视图挂载时 store.settings 等已就绪） -->
  <LoginBoard v-else-if="!store.authenticated || !store.workspaceReady" />

  <!-- 主工作台壳体 -->
  <div v-else class="flex min-h-dvh gap-3 p-2.5 sm:p-3">
    <!-- 移动端抽屉遮罩 -->
    <div
      v-if="mobileDrawerOpen"
      class="fixed inset-0 z-40 bg-black/50 backdrop-blur-xs lg:hidden"
      @click="mobileDrawerOpen = false"
    ></div>

    <!-- 精工可折叠侧边导航轨 -->
    <aside
      class="fixed inset-y-2.5 left-2.5 z-40 flex h-[calc(100dvh-20px)] shrink-0 flex-col overflow-hidden rounded-[16px] border border-[var(--line-subtle)] bg-[var(--surface)] shadow-[var(--shadow-card)] transition-[width,transform] duration-250 ease-[cubic-bezier(0.22,1,0.36,1)] lg:sticky lg:top-3 lg:h-[calc(100dvh-24px)] lg:translate-x-0"
      :class="[
        railCollapsed ? 'lg:w-[70px]' : 'lg:w-[238px]',
        mobileDrawerOpen
          ? 'w-[252px] translate-x-0 shadow-[var(--shadow-float)] lg:shadow-[var(--shadow-card)]'
          : '-translate-x-[calc(100%+20px)] lg:translate-x-0',
      ]"
    >
      <!-- 品牌标识区 -->
      <div
        class="flex h-15 shrink-0 items-center justify-between border-b border-[var(--line-subtle)] px-3.5"
        :class="railCollapsed ? 'lg:justify-center' : ''"
      >
        <button
          type="button"
          class="flex min-w-0 cursor-pointer items-center gap-2.5 text-left"
          :class="railCollapsed ? 'lg:hidden' : ''"
          @click="selectTab('dashboard')"
        >
          <AspLogoMark size="md" />
          <div class="min-w-0">
            <div class="truncate text-[15px] font-bold leading-tight tracking-[-0.03em] text-[var(--ink)]">
              Asp
            </div>
            <div class="truncate text-[10.5px] text-[var(--muted)]">
              v{{ store.dashboard?.version || '0.5.0' }} · 运营控制台
            </div>
          </div>
        </button>

        <button
          type="button"
          class="hidden h-9 w-9 items-center justify-center rounded-[9px] text-[var(--muted)] transition hover:bg-[var(--surface-alt)] hover:text-[var(--ink)] focus-visible:outline-2 focus-visible:outline-[var(--accent)] lg:inline-flex"
          :aria-expanded="!railCollapsed"
          :aria-label="railCollapsed ? '展开侧边栏' : '收起侧边栏'"
          :title="railCollapsed ? '展开侧边栏' : '收起侧边栏'"
          @click="toggleRail"
        >
          <PanelLeftOpen v-if="railCollapsed" class="h-4 w-4" />
          <PanelLeftClose v-else class="h-4 w-4" />
        </button>
        <button
          type="button"
          class="inline-flex h-9 w-9 items-center justify-center rounded-[9px] text-[var(--muted)] hover:bg-[var(--surface-alt)] lg:hidden"
          aria-label="关闭导航"
          @click="mobileDrawerOpen = false"
        >
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- 5 大语义分组导航 -->
      <nav class="flex-1 overflow-y-auto px-2.5 py-2.5" aria-label="主导航">
        <div v-for="(group, gi) in navGroups" :key="group.title" :class="gi > 0 ? 'mt-3.5' : ''">
          <div
            class="mb-1.5 px-2.5 text-[10.5px] font-semibold tracking-[0.06em] text-[var(--muted)]/85"
            :class="railCollapsed ? 'lg:hidden' : ''"
          >
            {{ group.title }}
          </div>
          <div
            v-if="gi > 0 && railCollapsed"
            class="mx-2 my-2 hidden h-px bg-[var(--line-subtle)] lg:block"
          ></div>

          <div class="space-y-0.5">
            <button
              v-for="item in group.items"
              :key="item.key"
              type="button"
              class="group relative flex w-full items-center rounded-[9px] text-[12.5px] transition-all duration-150 focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
              :class="[
                railCollapsed ? 'gap-2.5 px-2.5 py-2 lg:h-11 lg:justify-center lg:gap-0 lg:px-0' : 'gap-2.5 px-2.5 py-1.5',
                activeTab === item.key
                  ? 'bg-[var(--accent-soft)] font-semibold text-[var(--accent)]'
                  : 'font-medium text-[var(--ink-secondary)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]',
              ]"
              :title="railCollapsed ? item.label : undefined"
              :aria-current="activeTab === item.key ? 'page' : undefined"
              @click="selectTab(item.key)"
            >
              <!-- 左侧高亮指示条 -->
              <span
                v-if="activeTab === item.key"
                class="absolute left-0 top-1/2 h-4 w-[3px] -translate-y-1/2 rounded-r-full bg-[var(--accent)]"
                :class="railCollapsed ? 'lg:hidden' : ''"
              ></span>
              <component
                :is="item.icon"
                class="h-[16px] w-[16px] shrink-0 transition-transform duration-150 group-hover:scale-105"
                :class="activeTab === item.key ? 'text-[var(--accent)]' : 'opacity-65 group-hover:opacity-100'"
              />
              <span :class="railCollapsed ? 'flex-1 truncate text-left lg:sr-only' : 'flex-1 truncate text-left'">
                {{ item.label }}
              </span>
              <span
                v-if="item.key === 'tasks' && runningCount > 0"
                class="tabular-nums rounded-full bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-bold text-[var(--accent-ink)]"
                :class="railCollapsed ? 'lg:hidden' : ''"
              >
                {{ runningCount }}
              </span>
              <span
                v-if="item.key === 'tasks' && runningCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-full bg-[var(--accent)] lg:absolute lg:right-2.5 lg:top-2.5 lg:block"
              ></span>
              <span
                v-if="item.key === 'history' && dueFollowUpsCount > 0"
                class="tabular-nums rounded-full bg-amber-600 px-1.5 py-0.5 text-[10px] font-bold text-white dark:bg-amber-400 dark:text-[#1c1200]"
                :class="railCollapsed ? 'lg:hidden' : ''"
                :title="`${dueFollowUpsCount} 条预约回访已到期`"
              >
                {{ dueFollowUpsCount > 99 ? '99+' : dueFollowUpsCount }}
              </span>
              <span
                v-if="item.key === 'history' && dueFollowUpsCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-full bg-amber-500 lg:absolute lg:right-2.5 lg:top-2.5 lg:block"
                :title="`${dueFollowUpsCount} 条预约回访已到期`"
              ></span>
              <span
                v-if="item.key === 'roles' && pendingRoleDraftsCount > 0"
                class="tabular-nums rounded-full bg-amber-600 px-1.5 py-0.5 text-[10px] font-bold text-white dark:bg-amber-400 dark:text-[#1c1200]"
                :class="railCollapsed ? 'lg:hidden' : ''"
                :title="`${pendingRoleDraftsCount} 份每日简报草稿待审核发布`"
              >
                {{ pendingRoleDraftsCount > 99 ? '99+' : pendingRoleDraftsCount }}
              </span>
              <span
                v-if="item.key === 'roles' && pendingRoleDraftsCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-full bg-amber-500 lg:absolute lg:right-2.5 lg:top-2.5 lg:block"
                :title="`${pendingRoleDraftsCount} 份每日简报草稿待审核发布`"
              ></span>
              <span
                v-if="item.key === 'bots' && botInboxUnreadCount > 0"
                class="tabular-nums rounded-full bg-amber-600 px-1.5 py-0.5 text-[10px] font-bold text-white dark:bg-amber-400 dark:text-[#1c1200]"
                :class="railCollapsed ? 'lg:hidden' : ''"
                :title="`${botInboxUnreadCount} 条托管 Bot 客服消息待读`"
              >
                {{ botInboxUnreadCount > 99 ? '99+' : botInboxUnreadCount }}
              </span>
              <span
                v-if="item.key === 'bots' && botInboxUnreadCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-full bg-amber-500 lg:absolute lg:right-2.5 lg:top-2.5 lg:block"
                :title="`${botInboxUnreadCount} 条托管 Bot 客服消息待读`"
              ></span>
              <span
                v-if="item.key === 'omnichannel' && store.omniUnreadCount > 0"
                class="tabular-nums rounded-full bg-[var(--accent)] px-1.5 py-0.5 text-[10px] font-bold text-[var(--accent-ink)]"
                :class="railCollapsed ? 'lg:hidden' : ''"
                :title="`${store.omniUnreadCount} 条全渠道社媒未读消息`"
              >
                {{ store.omniUnreadCount > 99 ? '99+' : store.omniUnreadCount }}
              </span>
              <span
                v-if="item.key === 'omnichannel' && store.omniUnreadCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-full bg-[var(--accent)] lg:absolute lg:right-2.5 lg:top-2.5 lg:block"
                :title="`${store.omniUnreadCount} 条全渠道社媒未读消息`"
              ></span>
            </button>
          </div>
        </div>
      </nav>

      <!-- 底部在线状态与账户面板 -->
      <div class="shrink-0 border-t border-[var(--line-subtle)] p-2.5">
        <div
          class="flex items-center justify-between gap-2 rounded-[11px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-2.5"
          :class="railCollapsed ? 'lg:flex-col lg:gap-2' : ''"
        >
          <div
            class="flex min-w-0 items-center gap-2.5"
            :title="store.sseConnected ? 'SSE 实时通道已连接' : 'SSE 重连中'"
          >
            <span class="relative flex h-2.5 w-2.5 shrink-0">
              <span
                v-if="store.sseConnected"
                class="absolute inline-flex h-full w-full animate-ping rounded-full bg-emerald-400 opacity-50"
              ></span>
              <span
                class="relative inline-flex h-2.5 w-2.5 rounded-full"
                :class="store.sseConnected ? 'bg-emerald-500' : 'bg-amber-500'"
              ></span>
            </span>
            <div class="min-w-0" :class="railCollapsed ? 'lg:hidden' : ''">
              <div class="flex items-center gap-1.5">
                <span class="truncate text-xs font-semibold text-[var(--ink)]">{{ store.username }}</span>
                <span class="shrink-0 whitespace-nowrap rounded-full border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[9.5px] font-medium text-[var(--muted)]">
                  {{ roleLabel(store.role) }}
                </span>
              </div>
              <div class="text-[10.5px] text-[var(--muted)]">
                {{ store.sseConnected ? '实时同步在线' : '正在重连…' }}
              </div>
              <div
                v-if="store.allowedTags.length > 0"
                class="mt-1 flex flex-wrap gap-1"
                :title="`仅限访问标签分组：${store.allowedTags.join('、')}`"
              >
                <span
                  v-for="tg in store.allowedTags.slice(0, 2)"
                  :key="tg"
                  class="rounded bg-[var(--accent-soft)] px-1.5 py-0.5 text-[9.5px] font-semibold text-[var(--accent)]"
                >
                  限 #{{ tg }}
                </span>
                <span
                  v-if="store.allowedTags.length > 2"
                  class="text-[9.5px] text-[var(--muted)]"
                >
                  +{{ store.allowedTags.length - 2 }}
                </span>
              </div>
            </div>
          </div>
          <button
            type="button"
            class="inline-flex h-7 shrink-0 items-center justify-center gap-1 whitespace-nowrap rounded-[7px] px-2 text-xs font-medium text-[var(--muted)] transition hover:bg-[var(--surface-hover)] hover:text-[var(--ink)] disabled:opacity-50"
            title="退出登录"
            :disabled="loggingOut"
            @click="doLogout"
          >
            <LogOut class="h-3.5 w-3.5" />
            <span :class="railCollapsed ? 'lg:hidden' : ''">退出</span>
          </button>
        </div>
      </div>
    </aside>

    <!-- 右侧主工作列 -->
    <div class="flex min-w-0 flex-1 flex-col gap-3">
      <!-- 磨砂悬浮顶栏（sticky + 顶边防漏遮罩 + backdrop-blur-xl） -->
      <div class="sticky top-0 z-20 -mt-2.5 rounded-b-[14px] bg-[var(--bg)] pt-2.5 sm:-mt-3 sm:pt-3 after:pointer-events-none after:absolute after:inset-x-2 after:top-full after:h-3 after:bg-gradient-to-b after:from-[var(--bg)]/55 after:to-transparent">
        <header
          class="flex h-15 shrink-0 items-center justify-between gap-4 rounded-[14px] border border-[var(--line-subtle)] bg-[var(--surface-glass)] px-4 shadow-[var(--shadow-card)] backdrop-blur-xl sm:px-5"
        >
          <div class="flex min-w-0 items-center gap-3">
            <button
              type="button"
              class="inline-flex h-9 w-9 items-center justify-center rounded-[9px] bg-[var(--surface-alt)] text-[var(--ink)] transition hover:bg-[var(--surface-hover)] lg:hidden"
              aria-label="打开导航"
              @click="mobileDrawerOpen = true"
            >
              <Menu class="h-4 w-4" />
            </button>
            <div class="min-w-0">
              <div class="flex items-center gap-2">
                <span class="hidden text-[11px] font-medium text-[var(--muted)] sm:inline">
                  {{ currentGroupTitle }}
                </span>
                <span class="hidden text-[11px] text-[var(--muted)]/50 sm:inline">/</span>
                <h1 class="truncate text-[15.5px] font-bold tracking-[-0.025em] text-[var(--ink)]">
                  {{ currentNav.label }}
                </h1>
                <button
                  v-if="runningCount > 0"
                  type="button"
                  class="badge badge-blue tabular-nums shrink-0 cursor-pointer transition hover:ring-1 hover:ring-[var(--accent-ring)]"
                  title="点击直达运行中任务列表"
                  @click="selectTab(validTabs.has('tasks') ? 'tasks' : 'auto_reply')"
                >
                  <span class="h-1.5 w-1.5 animate-pulse rounded-full bg-[var(--accent)]"></span>
                  运行中 {{ runningCount }}
                </button>
              </div>
              <p class="hidden truncate text-[11.5px] text-[var(--muted)] md:block">
                {{ currentNav.subtitle }}
              </p>
            </div>
          </div>

          <div class="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              class="btn btn-sm hidden items-center gap-2.5 !rounded-full !bg-[var(--surface-alt)] text-[var(--muted)] sm:inline-flex"
              title="快速跳转页面或账号（⌘K / Ctrl+K）"
              @click="paletteOpen = true"
            >
              <Search class="h-3.5 w-3.5" />
              <span class="text-xs">快速搜索或跳转…</span>
              <kbd class="mono rounded-full border border-[var(--line-subtle)] bg-[var(--surface)] px-1.5 py-0.5 text-[10px] font-semibold text-[var(--muted)]">
                ⌘K
              </kbd>
            </button>
            <button
              v-if="runningCount > 0 && canStopAll"
              type="button"
              class="btn btn-danger btn-sm"
              :disabled="stoppingAll"
              @click="stopAll"
            >
              <Square class="h-3 w-3 fill-current" />
              {{ stoppingAll ? '正在停止…' : '停止全部' }}
            </button>
            <button
              type="button"
              class="btn btn-sm !px-2.5"
              :title="store.theme === 'dark' ? '切换到浅色工作室' : '切换到碳黑模式'"
              :aria-label="store.theme === 'dark' ? '切换到浅色模式' : '切换到暗色模式'"
              @click="toggleTheme"
            >
              <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5 text-amber-400" />
              <Moon v-else class="h-3.5 w-3.5" />
            </button>
            <button type="button" class="btn btn-sm" :disabled="refreshing" @click="handleRefresh">
              <RefreshCw class="h-3.5 w-3.5" :class="refreshing ? 'animate-spin' : ''" />
              <span class="hidden sm:inline">同步</span>
            </button>
          </div>
        </header>
      </div>

      <!-- 默认弱密码安全警示条 -->
      <div
        v-if="store.isDefaultPassword && !store.defaultPasswordBannerDismissed"
        class="flex flex-wrap items-center justify-between gap-3 rounded-[12px] border border-amber-500/25 bg-amber-500/10 px-4 py-2.5 text-xs text-amber-900 dark:text-amber-200"
      >
        <div class="flex items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-amber-600 dark:text-amber-400" />
          <span>
            当前管理后台仍在使用默认弱密码（如
            <code class="mono rounded bg-black/8 px-1.5 py-0.5 font-semibold dark:bg-amber-400/20">admin123</code>
            或模板占位密码），公网部署请立即在线修改。
          </span>
        </div>
        <div class="flex items-center gap-1.5">
          <button
            type="button"
            class="btn btn-primary btn-xs"
            @click="store.settingsOpenTab = 'security'; selectTab('settings')"
          >
            立即修改密码
          </button>
          <button
            type="button"
            class="inline-flex h-6 w-6 items-center justify-center rounded-md transition hover:bg-black/10 dark:hover:bg-white/10"
            title="暂时关闭提示"
            @click="store.defaultPasswordBannerDismissed = true"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      <!-- 主内容区（平滑视图切换过渡） -->
      <main class="min-w-0 flex-1">
        <Transition name="view-fade" mode="out-in">
          <DashboardView v-if="activeTab === 'dashboard'" key="dashboard" @navigate="selectTab" />
          <AccountsView
            v-else-if="activeTab === 'accounts'"
            key="accounts"
            @navigate="selectTab"
            @open-history="
              (aid: string) => {
                store.historyAccountId = aid
                selectTab('history')
              }
            "
          />
          <AccountRolesView
            v-else-if="activeTab === 'roles'"
            key="roles"
            @navigate="selectTab"
          />
          <BotsView v-else-if="activeTab === 'bots'" key="bots" @navigate="selectTab" />
          <ProfileView v-else-if="activeTab === 'profile'" key="profile" />
          <WarmupView v-else-if="activeTab === 'warmup'" key="warmup" @navigate="selectTab" />
          <HistoryView v-else-if="activeTab === 'history'" key="history" @navigate="selectTab" />
          <OmnichannelView
            v-else-if="activeTab === 'omnichannel'"
            key="omnichannel"
            @navigate="selectTab"
          />
          <AutoReplyView v-else-if="activeTab === 'auto_reply'" key="auto_reply" />
          <GroupDirectoryView
            v-else-if="activeTab === 'group_directory'"
            key="group_directory"
            @navigate="selectTab"
          />
          <JoinGroupsView v-else-if="activeTab === 'join'" key="join" />
          <BroadcastView v-else-if="activeTab === 'broadcast'" key="broadcast" @navigate="selectTab" />
          <ChannelRelayView
            v-else-if="activeTab === 'channel_relay'"
            key="channel_relay"
            @navigate="selectTab"
          />
          <LeaveGroupsView v-else-if="activeTab === 'leave'" key="leave" />
          <PhoneInviteView
            v-else-if="activeTab === 'phone_invite'"
            key="phone_invite"
            @navigate="selectTab"
          />
          <LeadScrapeView v-else-if="activeTab === 'leads'" key="leads" @navigate="selectTab" />
          <DirectView v-else-if="activeTab === 'direct_list'" key="direct_list" mode="list" @navigate="selectTab" />
          <DirectView v-else-if="activeTab === 'direct_batch'" key="direct_batch" mode="batch" @navigate="selectTab" />
          <DirectView v-else-if="activeTab === 'direct_watch'" key="direct_watch" mode="watch" @navigate="selectTab" />
          <DirectView v-else-if="activeTab === 'direct_keyword'" key="direct_keyword" mode="keyword" @navigate="selectTab" />
          <TasksRecoveryView v-else-if="activeTab === 'tasks'" key="tasks" @navigate="selectTab" />
          <LogsView v-else-if="activeTab === 'logs'" key="logs" @navigate="selectTab" />
          <SettingsView v-else-if="activeTab === 'settings'" key="settings" @navigate="selectTab" />
        </Transition>
      </main>
    </div>

    <TaskDetailModal @navigate="selectTab" />
    <ConfirmDialog />
    <CommandPalette
      :open="paletteOpen"
      :nav-items="flatNav"
      @close="paletteOpen = false"
      @select-tab="selectTab"
      @refresh="handleRefresh"
    />
  </div>
</template>
