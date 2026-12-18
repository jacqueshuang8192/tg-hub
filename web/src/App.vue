<script setup lang="ts">
/**
 * 电报多账号运营控制台根组件。
 *
 * 负责全局登录态引导、侧边导航栏与 Hash 路由切换、全局键盘快捷键（⌘K / Esc）、
 * 悬浮 Toast 提示，以及挂载主工作区各业务视图与全局弹窗。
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
  Radio,
  RefreshCw,
  Search,
  Send,
  Settings,
  ShieldAlert,
  Square,
  Sun,
  UserCog,
  UserMinus,
  UserPlus,
  Users,
  X,
} from 'lucide-vue-next'
import { api, roleLabel, type UserRole } from './api/client'
import ConfirmDialog from './components/ConfirmDialog.vue'
import TaskDetailModal from './components/TaskDetailModal.vue'
import CommandPalette from './components/layout/CommandPalette.vue'
import LoginBoard from './components/layout/LoginBoard.vue'
import {
  askConfirm,
  clearSessionState,
  connectSse,
  disconnectSse,
  refreshAll,
  resolveConfirm,
  store,
  toast,
  toggleTheme,
} from './stores/app'
import DashboardView from './views/DashboardView.vue'

// 除首页外的所有业务视图采用异步按需懒加载，显著减小首屏 JS 体积并加快初次打开速度
const AccountsView = defineAsyncComponent(() => import('./views/AccountsView.vue'))
const AutoReplyView = defineAsyncComponent(() => import('./views/AutoReplyView.vue'))
const BroadcastView = defineAsyncComponent(() => import('./views/BroadcastView.vue'))
const DirectView = defineAsyncComponent(() => import('./views/DirectView.vue'))
const HistoryView = defineAsyncComponent(() => import('./views/HistoryView.vue'))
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
const paletteOpen = ref(false)

const allNavGroups: NavGroup[] = [
  {
    title: '工作台',
    items: [
      {
        key: 'dashboard',
        label: '首页概览',
        subtitle: '全局运行态、7/14/30 天深度运营报表与智能死群诊断',
        icon: Home,
        roles: ['admin', 'operator', 'support'],
      },
    ],
  },
  {
    title: '账号与养号',
    items: [
      {
        key: 'accounts',
        label: '账号管理',
        subtitle: '协议号 / ZIP 导入、多标签分组、主号登录、双向检测、批量代理与归档',
        icon: Users,
        roles: ['admin', 'operator'],
      },
      {
        key: 'profile',
        label: '批量修改',
        subtitle: '统一更新姓名、简介、头像与随机用户名查重',
        icon: UserCog,
        roles: ['admin', 'operator'],
      },
      {
        key: 'warmup',
        label: '自动养号',
        subtitle: '模拟人类浏览公开频道、标记已读、随机 Emoji 互动与每日定时保活',
        icon: Flame,
        roles: ['admin', 'operator'],
      },
    ],
  },
  {
    title: '客服与消息',
    items: [
      {
        key: 'history',
        label: '收件箱 / 消息',
        subtitle: '单号完整对话与全号聚合收件箱，自动提取 777000 验证码并支持在线回复',
        icon: Inbox,
        roles: ['admin', 'operator', 'support'],
      },
      {
        key: 'auto_reply',
        label: '自动回复',
        subtitle: '多账号私聊关键词/正则/兜底自动回复、单用户冷却与高意向告警',
        icon: Bot,
        roles: ['admin', 'operator', 'support'],
      },
      {
        key: 'join',
        label: '批量加群',
        subtitle: '公开链接、私有邀请、共享文件夹与主号群组同步',
        icon: UserPlus,
        roles: ['admin', 'operator'],
      },
      {
        key: 'broadcast',
        label: '批量群发',
        subtitle: '多轮群发、模板随机化、限流协同与失败自动退群',
        icon: Send,
        roles: ['admin', 'operator'],
      },
      {
        key: 'leave',
        label: '批量退群',
        subtitle: '按间隔批量退出已加入群组或频道，自动保护群主',
        icon: UserMinus,
        roles: ['admin', 'operator'],
      },
      {
        key: 'leads',
        label: '线索采集',
        subtitle: '采集可见群成员或近期活跃发言者，过滤导出并一键带入指定名单私发',
        icon: Crosshair,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_list',
        label: '名单私发',
        subtitle: '粘贴 @用户名或用户 ID 名单批量私发，支持多发送号轮询与永久防重',
        icon: ListChecks,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_batch',
        label: '批量单发',
        subtitle: '流式读取可见成员并逐条私发，支持读写分离',
        icon: MessageSquare,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_watch',
        label: '检测私发',
        subtitle: '采集发言者并持续监控新消息，跨任务永久防重',
        icon: Radio,
        roles: ['admin', 'operator'],
      },
      {
        key: 'direct_keyword',
        label: '关键词检测',
        subtitle: '实时监听新消息关键词并入队触发私信',
        icon: Activity,
        roles: ['admin', 'operator'],
      },
    ],
  },
  {
    title: '运维与系统',
    items: [
      {
        key: 'tasks',
        label: '任务恢复',
        subtitle: '持久化进度管理、断点续跑与结果未知项保护',
        icon: History,
        roles: ['admin', 'operator'],
      },
      {
        key: 'logs',
        label: '任务记录',
        subtitle: '操作流水查询、审计操作人追踪、多维筛选与 CSV / JSON 导出',
        icon: FileText,
        roles: ['admin', 'operator'],
      },
      {
        key: 'settings',
        label: '软件设置',
        subtitle: '全局代理测速、MySQL 数据库、RBAC 子账号权限与备份恢复',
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
// 切换低权限子账号登录后，若 URL Hash 残留原高权限页面，立即矫正回首页防止越权视图停留
watch(validTabs, (tabs) => {
  if (!tabs.has(activeTab.value)) {
    activeTab.value = 'dashboard'
    if (window.location.hash !== '#/dashboard') {
      window.history.replaceState(null, '', '#/dashboard')
    }
  }
})
const currentNav = computed(() => flatNav.value.find((i) => i.key === activeTab.value) || flatNav.value[0])
const runningCount = computed(
  () => store.tasks.filter((t) => ['执行中', '正在停止'].includes(t.status)).length,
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
    store.isDefaultPassword = me.is_default_password
    if (me.authenticated) {
      if (!validTabs.value.has(activeTab.value)) {
        activeTab.value = 'dashboard'
      }
      await refreshAll()
      connectSse()
    }
  } finally {
    store.authChecked = true
  }
}

async function doLogout() {
  await api.logout().catch(() => {})
  clearSessionState()
}

async function handleRefresh() {
  refreshing.value = true
  try {
    await refreshAll()
    toast('已同步最新状态', 'info')
  } catch (e: any) {
    toast(e.message || '刷新失败', 'error')
  } finally {
    refreshing.value = false
  }
}

async function stopAll() {
  const ok = await askConfirm({
    title: '停止全部运行中任务',
    message: `确定向当前 ${runningCount.value} 个运行中的任务发送停止信号？系统将等待当前进行中的请求结束并保存断点。`,
    confirmText: '确认全部停止',
    danger: true,
  })
  if (!ok) return
  try {
    const res = await api.stopAllTasks()
    toast(`正在停止 ${res.stopping} 个任务`, 'info')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

/** 全局键盘监听：支持 ⌘K / Ctrl+K 打开命令面板，Esc 逐层关闭悬浮弹窗。 */
function onGlobalKeydown(e: KeyboardEvent) {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
    if (!store.authenticated) return
    e.preventDefault()
    paletteOpen.value = !paletteOpen.value
    return
  }
  if (e.key === 'Escape') {
    if (paletteOpen.value) {
      e.preventDefault()
      paletteOpen.value = false
    } else if (store.confirmDialog) {
      e.preventDefault()
      resolveConfirm(false)
    } else if (store.detailTaskId) {
      e.preventDefault()
      store.detailTaskId = null
    } else if (mobileDrawerOpen.value) {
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
  <!-- Global Floating Toasts -->
  <div class="pointer-events-none fixed right-4 top-4 z-[80] flex max-w-sm flex-col gap-2">
    <div
      v-for="t in store.toasts"
      :key="t.id"
      class="pointer-events-auto flex items-center gap-2 rounded-[6px] px-3.5 py-2.5 text-[12.5px] font-medium shadow-[var(--shadow-float)]"
      :class="{
        'bg-[#0a6b48] text-white': t.type === 'success',
        'bg-[#cf2a37] text-white': t.type === 'error',
        'bg-[var(--ink-field)] text-[var(--ink-field-text)]': t.type === 'info',
      }"
    >
      <CheckCircle2 v-if="t.type === 'success'" class="h-4 w-4 shrink-0" />
      <ShieldAlert v-else-if="t.type === 'error'" class="h-4 w-4 shrink-0" />
      <span>{{ t.text }}</span>
    </div>
  </div>

  <!-- Loading State -->
  <div v-if="!store.authChecked" class="flex min-h-dvh items-center justify-center bg-[var(--bg)] p-2">
    <div class="card flex items-center gap-3 px-6 py-4 text-sm font-medium text-[var(--ink)]">
      <span class="h-2 w-2 rounded-[2px] bg-[var(--accent)]"></span>
      正在连接服务端…
    </div>
  </div>

  <!-- 管理员双栏看板登录屏 -->
  <LoginBoard v-else-if="!store.authenticated" />

  <!-- Main Packed Board Workspace (8px gutters, flat filled tiles, zero hairlines/shadows) -->
  <div v-else class="flex min-h-dvh gap-2 bg-[var(--bg)] p-2">
    <!-- Mobile Drawer Backdrop -->
    <div
      v-if="mobileDrawerOpen"
      class="fixed inset-0 z-40 bg-black/50 lg:hidden"
      @click="mobileDrawerOpen = false"
    ></div>

    <!-- Flat Board Navigation Rail -->
    <aside
      class="fixed inset-y-2 left-2 z-40 flex h-[calc(100dvh-16px)] shrink-0 flex-col overflow-hidden rounded-[6px] bg-[var(--surface)] transition-[width,transform] duration-200 ease-out lg:sticky lg:top-2 lg:translate-x-0"
      :class="[
        railCollapsed ? 'lg:w-[64px]' : 'lg:w-[228px]',
        mobileDrawerOpen ? 'w-[244px] translate-x-0 shadow-[var(--shadow-float)] lg:shadow-none' : '-translate-x-[calc(100%+16px)] lg:translate-x-0',
      ]"
    >
      <!-- Brand Header inside Rail -->
      <div
        class="flex h-14 shrink-0 items-center px-3"
        :class="railCollapsed ? 'lg:justify-center' : 'justify-between'"
      >
        <div v-if="!railCollapsed" class="flex min-w-0 items-center gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <Send class="h-3.5 w-3.5" />
          </div>
          <span class="truncate text-[14.5px] font-bold tracking-[-0.02em] text-[var(--ink)]">
            电报控制台
          </span>
        </div>
        <button
          class="hidden h-8 w-8 items-center justify-center rounded-[6px] text-[var(--muted)] transition hover:bg-[var(--surface-alt)] hover:text-[var(--ink)] focus-visible:outline-2 focus-visible:outline-[var(--accent)] lg:inline-flex"
          :aria-expanded="!railCollapsed"
          :aria-label="railCollapsed ? '展开侧边栏' : '收起侧边栏'"
          :title="railCollapsed ? '展开侧边栏' : '收起侧边栏'"
          @click="toggleRail"
        >
          <PanelLeftOpen v-if="railCollapsed" class="h-4 w-4" />
          <PanelLeftClose v-else class="h-4 w-4" />
        </button>
        <button
          class="inline-flex h-8 w-8 items-center justify-center rounded-[6px] text-[var(--muted)] hover:bg-[var(--surface-alt)] lg:hidden"
          aria-label="关闭导航"
          @click="mobileDrawerOpen = false"
        >
          <X class="h-4 w-4" />
        </button>
      </div>

      <!-- Grouped Navigation -->
      <nav class="flex-1 overflow-y-auto px-2 pb-2 pt-1" aria-label="主导航">
        <div v-for="(group, gi) in navGroups" :key="group.title" :class="gi > 0 ? 'mt-2.5' : ''">
          <div
            v-if="!railCollapsed"
            class="mb-1 px-2.5 text-[11px] font-medium text-[var(--muted)]"
          >
            {{ group.title }}
          </div>
          <div v-else-if="gi > 0" class="mx-2 my-1.5 h-[2px] rounded-full bg-[var(--surface-alt)]"></div>

          <div class="space-y-0.5">
            <button
              v-for="item in group.items"
              :key="item.key"
              class="group relative flex w-full items-center rounded-[6px] text-[12.5px] transition-colors duration-150 focus-visible:outline-2 focus-visible:outline-[var(--accent)]"
              :class="[
                railCollapsed ? 'px-2.5 py-1.5 lg:h-9 lg:justify-center lg:px-0' : 'gap-2.5 px-2.5 py-1.5',
                activeTab === item.key
                  ? 'bg-[var(--ink-field)] font-semibold text-[var(--ink-field-text)]'
                  : 'font-medium text-[var(--ink-secondary)] hover:bg-[var(--surface-alt)] hover:text-[var(--ink)]',
              ]"
              :title="railCollapsed ? item.label : undefined"
              :aria-current="activeTab === item.key ? 'page' : undefined"
              @click="selectTab(item.key)"
            >
              <component
                :is="item.icon"
                class="h-[16px] w-[16px] shrink-0"
                :class="activeTab === item.key ? 'opacity-100' : 'opacity-65 group-hover:opacity-100'"
              />
              <span :class="railCollapsed ? 'lg:sr-only' : 'flex-1 truncate text-left'">
                {{ item.label }}
              </span>
              <span
                v-if="item.key === 'tasks' && runningCount > 0 && !railCollapsed"
                class="tabular-nums rounded-[4px] bg-[var(--accent)] px-1.5 py-0.5 text-[10.5px] font-semibold text-white"
              >
                {{ runningCount }}
              </span>
              <span
                v-if="item.key === 'tasks' && runningCount > 0 && railCollapsed"
                class="hidden h-2 w-2 rounded-[2px] bg-[var(--accent)] lg:absolute lg:right-2 lg:top-2 lg:block"
              ></span>
            </button>
          </div>
        </div>
      </nav>

      <!-- Always-Visible Flat Status Footer Tile -->
      <div class="shrink-0 p-2">
        <div
          class="flex items-center rounded-[6px] bg-[var(--surface-alt)] p-2.5"
          :class="railCollapsed ? 'justify-between lg:flex-col lg:gap-2' : 'justify-between gap-2'"
        >
          <div
            class="flex min-w-0 items-center gap-2"
            :title="store.sseConnected ? 'SSE 实时通道已连接' : 'SSE 重连中'"
          >
            <span
              class="h-2 w-2 shrink-0 rounded-[2px]"
              :class="store.sseConnected ? 'bg-[#0e9f6e]' : 'bg-amber-500'"
            ></span>
            <div v-if="!railCollapsed" class="min-w-0">
              <div class="flex items-center gap-1.5">
                <span class="truncate text-xs font-semibold text-[var(--ink)]">{{ store.username }}</span>
                <span class="rounded-[3px] bg-[var(--surface)] px-1 py-0.5 text-[9.5px] font-medium text-[var(--muted)]">
                  {{ roleLabel(store.role) }}
                </span>
              </div>
              <div class="text-[11px] text-[var(--muted)]">
                {{ store.sseConnected ? '实时同步中' : '重连中…' }}
              </div>
            </div>
          </div>
          <button
            class="inline-flex h-7 items-center justify-center gap-1 rounded-[4px] px-2 text-xs font-medium text-[var(--muted)] transition hover:bg-[var(--surface-hover)] hover:text-[var(--ink)]"
            title="退出登录"
            @click="doLogout"
          >
            <LogOut class="h-3.5 w-3.5" />
            <span v-if="!railCollapsed">退出</span>
          </button>
        </div>
      </div>
    </aside>

    <!-- Main Right Column (8px vertical board gutter) -->
    <div class="flex min-w-0 flex-1 flex-col gap-2">
      <!-- 吸顶顶栏外层叠加实色背景遮罩（覆盖顶部 8px 缝隙，彻底消除滚动时下方卡片从顶栏上方透出） -->
      <div class="sticky top-0 z-20 -mt-2 bg-[var(--bg)] pt-2">
        <header
          class="flex h-14 shrink-0 items-center justify-between gap-4 rounded-[6px] bg-[var(--surface)] px-5"
        >
        <div class="flex min-w-0 items-center gap-3">
          <button
            class="inline-flex h-8 w-8 items-center justify-center rounded-[6px] bg-[var(--surface-alt)] text-[var(--ink)] transition hover:bg-[var(--surface-hover)] lg:hidden"
            aria-label="打开导航"
            @click="mobileDrawerOpen = true"
          >
            <Menu class="h-4 w-4" />
          </button>
          <div class="flex min-w-0 items-baseline gap-3">
            <h1 class="truncate text-[16px] font-bold tracking-[-0.02em] text-[var(--ink)]">
              {{ currentNav.label }}
            </h1>
            <p class="hidden truncate text-[12.5px] text-[var(--muted)] md:block">
              {{ currentNav.subtitle }}
            </p>
            <span v-if="runningCount > 0" class="badge badge-blue tabular-nums shrink-0">
              运行中 {{ runningCount }}
            </span>
          </div>
        </div>

        <div class="flex shrink-0 items-center gap-1.5">
          <button
            class="btn btn-sm hidden items-center gap-2 text-[var(--muted)] sm:inline-flex"
            title="快速跳转页面或账号（⌘K / Ctrl+K）"
            @click="paletteOpen = true"
          >
            <Search class="h-3.5 w-3.5" />
            <span class="text-xs">快捷跳转</span>
            <kbd class="mono rounded bg-[var(--surface-alt)] px-1.5 py-0.5 text-[10px] font-semibold text-[var(--muted)]">
              ⌘K
            </kbd>
          </button>
          <button
            v-if="runningCount > 0 && store.role !== 'support'"
            class="btn btn-danger btn-sm"
            @click="stopAll"
          >
            <Square class="h-3 w-3 fill-current" />
            停止全部
          </button>
          <button
            class="btn btn-sm !px-2.5"
            :title="store.theme === 'dark' ? '切换到浅色模式' : '切换到暗色模式'"
            :aria-label="store.theme === 'dark' ? '切换到浅色模式' : '切换到暗色模式'"
            @click="toggleTheme"
          >
            <Sun v-if="store.theme === 'dark'" class="h-3.5 w-3.5 text-amber-400" />
            <Moon v-else class="h-3.5 w-3.5" />
          </button>
          <button class="btn btn-sm" :disabled="refreshing" @click="handleRefresh">
            <RefreshCw class="h-3.5 w-3.5" :class="refreshing ? 'animate-spin' : ''" />
            <span class="hidden sm:inline">刷新</span>
          </button>
        </div>
        </header>
      </div>

      <!-- Default Password Security Warning Tile (flat board tile, adaptive dark mode) -->
      <div
        v-if="store.isDefaultPassword && !store.defaultPasswordBannerDismissed"
        class="flex flex-wrap items-center justify-between gap-3 rounded-[6px] bg-[#f8eccf] px-4 py-2.5 text-xs text-[#693f04] dark:bg-amber-500/15 dark:text-amber-200"
      >
        <div class="flex items-center gap-2">
          <AlertTriangle class="h-4 w-4 shrink-0 text-[#a56306] dark:text-amber-400" />
          <span>
            当前管理后台仍在使用默认弱密码（如
            <code class="mono rounded-[4px] bg-black/8 px-1.5 py-0.5 font-semibold dark:bg-amber-400/20">admin123</code>
            或模板占位密码），公网部署建议立即在线修改。
          </span>
        </div>
        <div class="flex items-center gap-1.5">
          <button class="btn btn-primary btn-xs" @click="selectTab('settings')">
            立即修改密码
          </button>
          <button
            class="inline-flex h-6 w-6 items-center justify-center rounded-[4px] transition hover:bg-black/10 dark:hover:bg-white/10"
            title="暂时关闭提示"
            @click="store.defaultPasswordBannerDismissed = true"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>
      </div>

      <!-- Main Board Canvas -->
      <main class="min-w-0 flex-1">
        <DashboardView v-if="activeTab === 'dashboard'" @navigate="selectTab" />
        <AccountsView
          v-else-if="activeTab === 'accounts'"
          @open-history="
            (aid: string) => {
              store.historyAccountId = aid
              selectTab('history')
            }
          "
        />
        <ProfileView v-else-if="activeTab === 'profile'" />
        <WarmupView v-else-if="activeTab === 'warmup'" />
        <HistoryView v-else-if="activeTab === 'history'" />
        <AutoReplyView v-else-if="activeTab === 'auto_reply'" />
        <JoinGroupsView v-else-if="activeTab === 'join'" />
        <BroadcastView v-else-if="activeTab === 'broadcast'" />
        <LeaveGroupsView v-else-if="activeTab === 'leave'" />
        <LeadScrapeView v-else-if="activeTab === 'leads'" @navigate="selectTab" />
        <DirectView v-else-if="activeTab === 'direct_list'" mode="list" />
        <DirectView v-else-if="activeTab === 'direct_batch'" mode="batch" />
        <DirectView v-else-if="activeTab === 'direct_watch'" mode="watch" />
        <DirectView v-else-if="activeTab === 'direct_keyword'" mode="keyword" />
        <TasksRecoveryView v-else-if="activeTab === 'tasks'" />
        <LogsView v-else-if="activeTab === 'logs'" />
        <SettingsView v-else-if="activeTab === 'settings'" />
      </main>
    </div>

    <TaskDetailModal />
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
