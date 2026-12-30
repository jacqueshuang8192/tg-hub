<script setup lang="ts">
/**
 * 全局快捷跳转命令面板（⌘K / Ctrl+K 呼出）。
 *
 * 支持按关键字检索全部功能页面、按手机号/备注/`#分组标签` 直达任意账号聊天记录，
 * 以及一键切入「全号聚合收件箱」、切换主题和数据刷新等快捷命令。
 */
import { computed, nextTick, ref, watch } from 'vue'
import { Search, X } from 'lucide-vue-next'
import { accountRoleTypeMeta, api, taskKindName } from '../../api/client'
import { store, toggleTheme } from '../../stores/app'
import AspLogoMark from './AspLogoMark.vue'

export interface PaletteNavItem {
  key: string
  label: string
  subtitle: string
}

interface PaletteEntry {
  id: string
  group: string
  title: string
  desc: string
  run: () => void
}

const props = defineProps<{
  open: boolean
  navItems: PaletteNavItem[]
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'select-tab', key: string): void
  (e: 'refresh'): void
}>()

const query = ref('')
const activeIdx = ref(0)
const inputRef = ref<HTMLInputElement | null>(null)
const listRef = ref<HTMLDivElement | null>(null)

function scrollActiveIntoView() {
  nextTick(() => {
    const container = listRef.value
    if (!container) return
    const el = container.querySelector<HTMLElement>(`[data-palette-idx="${activeIdx.value}"]`)
    if (el) el.scrollIntoView({ block: 'nearest' })
  })
}

watch(
  () => props.open,
  (val) => {
    if (val) {
      if (store.confirmDialog) {
        emit('close')
        return
      }
      query.value = ''
      activeIdx.value = 0
      if (store.role !== 'support' && store.managedBots.length === 0) {
        api
          .listBots()
          .then((res) => {
            if (store.authenticated && res?.bots) {
              store.managedBots = res.bots
            }
          })
          .catch(() => {})
      }
      nextTick(() => {
        if (!store.confirmDialog) inputRef.value?.focus()
      })
    }
  },
)

const items = computed<PaletteEntry[]>(() => {
  const q = query.value.trim().toLowerCase()
  const list: PaletteEntry[] = []

  for (const nav of props.navItems) {
    list.push({
      id: `nav:${nav.key}`,
      group: '功能页面',
      title: nav.label,
      desc: nav.subtitle,
      run: () => emit('select-tab', nav.key),
    })
  }

  // 直达运行中任务明细（无搜索词时仅展示前 6 条，输入关键字时检索全部运行中任务）
  const runningTasks = store.tasks.filter((x) => ['执行中', '正在停止'].includes(x.status))
  for (const t of q ? runningTasks : runningTasks.slice(0, 6)) {
    list.push({
      id: `task:${t.id}`,
      group: '运行中任务',
      title: t.name,
      desc: `${taskKindName(t.kind)} · ${t.summary || t.status}`,
      run: () => {
        store.detailTaskId = t.id
      },
    })
  }

  const canOpenTasks = props.navItems.some((n) => n.key === 'tasks')

  // 定时计划快搜（无搜索词时展示前 6 条，输入关键字时跨全部计划检索）
  if (canOpenTasks) {
    for (const j of q ? store.schedules : store.schedules.slice(0, 6)) {
      const stateLabel = j.enabled
        ? '已启用'
        : (j.last_status || '').includes('自动熔断暂停')
          ? '已熔断暂停'
          : '已暂停'
      const streakHint = (j.consecutive_failures || 0) > 0 ? ` · 连败 ${j.consecutive_failures} 次` : ''
      list.push({
        id: `sched:${j.id}`,
        group: '定时计划',
        title: j.name,
        desc: `${stateLabel}${streakHint} · ${j.schedule_kind === 'daily' ? `每日 ${j.daily_time}` : j.run_at}`,
        run: () => {
          store.tasksOpenSection = 'schedules'
          store.tasksSchedSearch = j.name
          emit('select-tab', 'tasks')
        },
      })
    }
  }

  // 自动回复规则快搜（支持跨全部规则检索，点击直接按规则名过滤并直达规则面板）
  for (const r of q ? store.autoReplyRules : store.autoReplyRules.slice(0, 8)) {
    list.push({
      id: `ar:${r.id}`,
      group: '自动回复规则',
      title: `P${r.priority} · ${r.name}`,
      desc: `${r.enabled ? '已启用' : '已停用'} · ${r.ai_enabled ? 'AI 智能' : r.match_mode === 'regex' ? '正则' : r.match_mode === 'any' ? '兜底欢迎语' : '关键词'} · 命中 ${r.hit_count || 0} 次`,
      run: () => {
        store.autoReplyOpenTab = 'rules'
        store.autoReplyPresetSearch = r.name
        emit('select-tab', 'auto_reply')
      },
    })
  }

  // 群发目标组预设快搜（点击直接带入预设目标并跳转批量群发）
  if (store.role !== 'support') {
    for (const p of q ? store.presets : store.presets.slice(0, 6)) {
      list.push({
        id: `preset:${p.id}`,
        group: '群发目标预设',
        title: p.name,
        desc: `包含 ${p.targets.length} 个预设群组/频道目标，点击一键带入批量群发`,
        run: () => {
          store.broadcastDraftTargets = p.targets.map((t) => ({ ...t }))
          emit('select-tab', 'broadcast')
        },
      })
    }

    // 账号角色方案快搜（点击直达账号角色矩阵并自动定位该角色）
    for (const r of q ? store.accountRoles : store.accountRoles.slice(0, 6)) {
      const meta = accountRoleTypeMeta(r.role_type)
      const schedDesc = r.schedule_enabled && r.schedule_time ? `每日 ${r.schedule_time}` : '手动触发'
      list.push({
        id: `role:${r.id}`,
        group: '账号角色方案',
        title: `${meta.label} · ${r.name}`,
        desc: `${r.enabled ? '已启用' : '已停用'} · ${schedDesc} · 绑定 ${r.account_ids.length} 号 / ${r.target_groups.length} 群`,
        run: () => {
          store.rolesPresetSearch = r.name
          emit('select-tab', 'roles')
        },
      })
    }
  }

  // 全渠道社媒客服（所有含客服权限角色均可直达）
  {
    const omni = store.dashboard?.omni_summary
    const badgeParts: string[] = []
    if (omni && (omni.sla_overdue_conversations || 0) > 0) badgeParts.push(`超时 ${omni.sla_overdue_conversations}`)
    if (omni && omni.unassigned_conversations > 0) badgeParts.push(`${omni.unassigned_conversations} 未认领`)
    if (omni && omni.unread_messages > 0) badgeParts.push(`${omni.unread_messages} 未读`)
    list.push({
      id: 'sub:omnichannel_inbox',
      group: '子模块直达',
      title: `全渠道社媒客服收件箱${badgeParts.length > 0 ? `（${badgeParts.join(' · ')}）` : ''}`,
      desc: '统一接待 WhatsApp / Messenger / Instagram / LINE / 企微 / QQ / 官网组件消息，支持批量处置、AI 摘要与 / 快捷话术',
      run: () => {
        store.omniPresetFilter = {
          subTab: 'inbox',
          status: 'open',
          scope: omni && omni.unassigned_conversations > 0 ? 'unassigned' : 'all',
        }
        emit('select-tab', 'omnichannel')
      },
    })
  }

  // 高频子模块直达
  if (store.role !== 'support') {
    const circuitBrokenCount = store.schedules.filter(
      (j) =>
        !j.enabled &&
        ((j.last_status || '').includes('自动熔断暂停') || (j.consecutive_failures || 0) >= 3),
    ).length
    if (canOpenTasks) {
      list.push({
        id: 'sub:circuit_broken_schedules',
        group: '子模块直达',
        title: `已熔断暂停的定时计划排查与一键恢复${circuitBrokenCount > 0 ? `（${circuitBrokenCount} 条熔断）` : ''}`,
        desc: '直达定时计划页筛选连续失败 ≥3 次自动熔断暂停的任务，支持查看失败原因并一键批量解除熔断重启',
        run: () => {
          store.tasksOpenSection = 'schedules'
          store.tasksSchedStatus = 'circuit_broken'
          emit('select-tab', 'tasks')
        },
      })
    }
    const degradedRolesCount = store.accountRoles.filter((r) => {
      if (!r.enabled) return false
      if ((r.last_status || '').includes('失败') || (r.last_status || '').includes('异常')) return true
      if ((store.roleSourceHealthMap[r.id] || []).some((s) => s.consecutive_failures >= 2)) return true
      if ((store.roleMembershipGaps[r.id] || []).length > 0) return true
      return false
    }).length
    list.push({
      id: 'sub:degraded_account_roles',
      group: '子模块直达',
      title: `异常/缺群账号角色排查${degradedRolesCount > 0 ? `（${degradedRolesCount} 个待处理）` : ''}`,
      desc: '直达账号角色矩阵聚焦运行报错、采集源连续异常或执行账号未入目标群的角色方案',
      run: () => {
        store.rolesPresetStatus = 'degraded'
        emit('select-tab', 'roles')
      },
    })
    list.push(
      {
        id: 'sub:proxy_pool',
        group: '子模块直达',
        title: '持久化代理资产池（测速 / 出口 IP 撞 IP 排查 / 故障迁移）',
        desc: '直达账号页并打开代理资产池，批量测速、探测真实公网出口 IP 排查撞 IP、按密度均衡绑号与一键迁移失效代理',
        run: () => {
          store.accountsPresetFilter = { openProxyPool: true }
          emit('select-tab', 'accounts')
        },
      },
      {
        id: 'sub:group_dir',
        group: '子模块直达',
        title: '群组资产库（重合群精简 & 防撞车群发）',
        desc: '跨账号聚合去重查看已加群健康度、批量退群、重合留 1 健康号与导出 CSV',
        run: () => emit('select-tab', 'group_directory'),
      },
      {
        id: 'sub:relay',
        group: '子模块直达',
        title: '7×24 频道/群组搬运与 AI 洗稿',
        desc: '多源监听搬运、相册合并、可复用预设与读取号/发布号双热备自动接管',
        run: () => emit('select-tab', 'channel_relay'),
      },
      {
        id: 'sub:phone_resolve',
        group: '子模块直达',
        title: '批量手机号转 TG UID 筛号工作台（通讯录 / 直查双模式 + .vcf 导入）',
        desc: '直达「筛号与拉群」批量清洗 E.164/vCard、查询 TG UID 与圈内热度、一键入 CRM 或带入拉群',
        run: () => {
          store.phoneInviteOpenTab = 'resolve'
          emit('select-tab', 'phone_invite')
        },
      },
      {
        id: 'sub:invite',
        group: '子模块直达',
        title: '批量拉人进群（全格式 @用户名 / +手机号 / TG UID + 多群轮询）',
        desc: '直达「筛号与拉群 → 批量拉人进群」支持混合目标格式、CRM/黑名单预检与隐私拦截降级私信',
        run: () => {
          store.phoneInviteOpenTab = 'invite'
          emit('select-tab', 'phone_invite')
        },
      },
      {
        id: 'sub:engage',
        group: '子模块直达',
        title: '定向帖子氛围组（支持最多 20 帖批量队列 / 浏览 / 点赞 / 投票 / 评论）',
        desc: '直达「自动养号 → 定向帖子氛围组」对多条频道帖连续协同增温互动',
        run: () => {
          store.warmupOpenTab = 'engage'
          emit('select-tab', 'warmup')
        },
      },
      {
        id: 'sub:crm_pool',
        group: '子模块直达',
        title: 'CRM 线索池与沉默客户多步递进追单（Drip）',
        desc: '查看漏斗转化、来源群 ROI、话术 A/B 榜、批量备注与创建多步沉默自动追单计划',
        run: () => {
          store.leadsPresetFilter = { tab: 'pool' }
          emit('select-tab', 'leads')
        },
      },
      {
        id: 'sub:forum_groups',
        group: '子模块直达',
        title: '话题超级群（Forum Topics）与群治理控制台',
        desc: '直达群组资产库筛选全部话题群，支持子话题/邀请链接归因/待审名单/48h审计日志/内容保护与共享文件夹打包',
        run: () => {
          store.groupDirPresetFilter = { scope: 'forum' }
          emit('select-tab', 'group_directory')
        },
      },
      {
        id: 'sub:public_group_search',
        group: '子模块直达',
        title: 'Telegram 全网公开群组与频道关键词发现',
        desc: '直达批量加群页调用 contacts.search 按关键词全网发现公开大群并一键勾选加群',
        run: () => {
          store.joinOpenTab = 'join'
          emit('select-tab', 'join')
        },
      },
      {
        id: 'sub:smart_leave',
        group: '子模块直达',
        title: '批量退群与智能废群清理（只读 / 小群 / 低成功率）',
        desc: '一键从资产库筛选只读禁言群、50 人以下小群或低群发成功率废群并批量退出（自动跳过群主）',
        run: () => emit('select-tab', 'leave'),
      },
      {
        id: 'sub:bots_matrix',
        group: '子模块直达',
        title: 'Telegram 多 Bot 矩阵管理与 7×24 自动托管',
        desc: '统一管理多个 Telegram Bot：在线改名/简介/命令菜单、Webhook、内联按钮自动回复、AI 知识库客服与全量订阅者广播',
        run: () => emit('select-tab', 'bots'),
      },
      {
        id: 'sub:account_roles',
        group: '子模块直达',
        title: '账号角色矩阵（拉群专员 / 气氛活跃员 / 每日信息收集员）',
        desc: '为账号分配拉人进群、AI 拟人暖群活跃或每日 RSS/网页/频道资讯收集发群角色，支持每日自动排班',
        run: () => emit('select-tab', 'roles'),
      },
      {
        id: 'sub:role_digest_drafts',
        group: '子模块直达',
        title: `每日信息收集简报审核草稿箱${(store.roleDigestDrafts || []).filter((d) => d.status === 'pending').length > 0 ? `（待审 ${(store.roleDigestDrafts || []).filter((d) => d.status === 'pending').length}）` : ''}`,
        desc: '直达账号角色矩阵并打开待审核每日简报草稿箱，支持在线修订后一键群发',
        run: () => {
          store.rolesOpenDrafts = true
          emit('select-tab', 'roles')
        },
      },
      {
        id: 'sub:bots_chat_inbox',
        group: '子模块直达',
        title: `托管 Bot 持久化双向客服对话台${(store.dashboard?.bots_summary?.inbox_unread_count || 0) > 0 ? `（未读 ${store.dashboard?.bots_summary?.inbox_unread_count}）` : ''}`,
        desc: '跨矩阵统一查看与回复全部托管 Bot 客户私信，支持引用气泡、发图片/文件、AI 润色与一键录入 CRM',
        run: () => {
          store.botsPresetAction = {
            openChatInbox: true,
            chatInboxAllUnread: (store.dashboard?.bots_summary?.inbox_unread_count || 0) > 0,
          }
          emit('select-tab', 'bots')
        },
      },
      {
        id: 'sub:relay_source_health',
        group: '子模块直达',
        title: '7×24 频道搬运监听源健康度与断更诊断',
        desc: '查看各上游搬运监听源的累计出帖、过滤跳过量、连续报错与 >24h 断更静默状态',
        run: () => {
          store.relayOpenSourceHealth = true
          emit('select-tab', 'channel_relay')
        },
      },
      {
        id: 'sub:risk_executive_report',
        group: '子模块直达',
        title: '全渠道经营复盘报告导出 & 毒代理/号段风控溯源',
        desc: '按代理供应商批次与导入标签归因封号/受限率，支持导出 Markdown / CSV 经营周报',
        run: () => {
          store.dashboardOpenRiskReport = true
          emit('select-tab', 'dashboard')
        },
      },
      {
        id: 'sub:write_blocked_groups',
        group: '子模块直达',
        title: '近 7 日禁言/拒发群筛查与一键解除跳过',
        desc: '统一查看在活跃角色、批量群发或频道搬运中被 Telegram 拒绝发言的账号-群并支持单号或整群一键解除',
        run: () => {
          store.groupDirPresetFilter = { scope: 'write_blocked' }
          emit('select-tab', 'group_directory')
        },
      },
      {
        id: 'sub:quota_exhausted_accounts',
        group: '子模块直达',
        title: '今日安全配额触顶账号排查',
        desc: '一键筛选今日私信、群发、加群或拉人配额已触顶的活跃账号，及时分流或扩容号池',
        run: () => {
          store.accountsPresetFilter = { status: 'quota_exhausted' }
          emit('select-tab', 'accounts')
        },
      },
      {
        id: 'sub:bot_matrix_overlap',
        group: '子模块直达',
        title: '多 Bot 矩阵增长漏斗、横向排行与跨 Bot 重合客户分析',
        desc: '对比全部托管 Bot 的近 14 天新增趋势、留存率、全矩阵去重独立受众、跨 Bot 重合 VIP 客户与一键 CSV 导出',
        run: () => {
          store.botsPresetAction = { openMatrixAnalytics: true }
          emit('select-tab', 'bots')
        },
      },
      {
        id: 'sub:self_heal_logs',
        group: '子模块直达',
        title: '自愈与熔断自动化运维流水（代理热迁移 / 定时熔断 / CRM 治理）',
        desc: '直达日志审计中心并自动聚焦代理池自动故障转移、定时计划连败熔断与热备接管流水',
        run: () => {
          store.logsPresetFilter = { quickPreset: 'self_heal', autoQuery: true }
          emit('select-tab', 'logs')
        },
      },
      {
        id: 'sub:bots_global_events',
        group: '子模块直达',
        title: '全矩阵多 Bot 聚合实时监控大屏',
        desc: '跨全部授权 Bot 实时查看用户来信、入群申请人工审批、防广告拦截与一键快捷回复',
        run: () => {
          store.botsPresetAction = { openGlobalFeed: true }
          emit('select-tab', 'bots')
        },
      },
      {
        id: 'sub:bots_sub_search',
        group: '子模块直达',
        title: '跨全矩阵 Bot 受众与群组全局反查',
        desc: '按 @用户名 / Chat ID / 标签 / 渠道跨全部 Bot 秒搜订阅者、查看去重独立受众并导出 CSV',
        run: () => {
          store.botsPresetAction = { openSubSearch: true }
          emit('select-tab', 'bots')
        },
      },
      {
        id: 'sub:ai_personas',
        group: '子模块直达',
        title: 'AI 批量生成拟真人设池（批量修改资料）',
        desc: '使用大模型一键生成差异化姓名库与 ≤70 字简介库，支持 JSON 导入导出复用',
        run: () => emit('select-tab', 'profile'),
      },
    )
  }
  list.push(
    {
      id: 'sub:kb',
      group: '子模块直达',
      title: 'AI 企业知识库 (FAQ) 与在线模拟器',
      desc: '直达知识库配置标准报价/售后口径，自动注入 7×24 自动回复与收件箱 AI 草稿',
      run: () => {
        store.autoReplyOpenTab = 'kb'
        emit('select-tab', 'auto_reply')
      },
    },
    {
      id: 'sub:unmatched_radar',
      group: '子模块直达',
      title: '私聊自动回复 · 未命中盲区提问雷达',
      desc: '查看 7×24 监听中未命中任何规则的真实客户高频提问，一键转建回复规则或补入 AI 知识库',
      run: () => {
        store.autoReplyOpenUnmatched = true
        emit('select-tab', 'auto_reply')
      },
    },
  )
  if (store.role !== 'support') {
    list.push(
      {
        id: 'sub:logs_roles',
        group: '子模块直达',
        title: '审计日志 · 账号角色矩阵执行流水',
        desc: '一键筛选拉群专员、气氛活跃员、每日早报收集与接力暖群历史流水',
        run: () => {
          store.logsPresetFilter = { quickPreset: 'roles', autoQuery: true }
          emit('select-tab', 'logs')
        },
      },
      {
        id: 'sub:logs_nurture',
        group: '子模块直达',
        title: '审计日志 · 新号自动孵化与满天毕业流水',
        desc: '一键筛选自动养号、渐进式新号孵化与满天毕业转正历史流水',
        run: () => {
          store.logsPresetFilter = { quickPreset: 'nurture', autoQuery: true }
          emit('select-tab', 'logs')
        },
      },
    )
  }
  if (store.role === 'admin') {
    list.push(
      {
        id: 'sub:monitor_metrics',
        group: '子模块直达',
        title: '实时运行遥测、Prometheus 监控与定时自毁队列',
        desc: '查看 MTProto 连接池水位、角色/Bot/盲区 Prometheus 指标与待自毁消息队列',
        run: () => {
          store.settingsOpenTab = 'monitor'
          emit('select-tab', 'settings')
        },
      },
      {
        id: 'sub:apikeys',
        group: '子模块直达',
        title: '开放 API Key、OpenAPI 3.0 规范与出站 Webhook 集成',
        desc: '签发 tghub_ 自动化令牌、一键下载 OpenAPI 3.0.3 JSON、查看 HMAC-SHA256 验签文档与投递流水',
        run: () => {
          store.settingsOpenTab = 'security'
          emit('select-tab', 'settings')
        },
      },
    )
  }

  if (store.role !== 'support') {
    const abnormalBots = store.managedBots.filter((b) => b.status === 'Token异常')
    if (abnormalBots.length > 0) {
      const firstBad = abnormalBots[0]
      list.push({
        id: 'sub:bots_token_error',
        group: '子模块直达',
        title: `Token 异常 Bot 紧急排查与换绑（${abnormalBots.length} 个异常）`,
        desc: `直达首个 Token 失效 Bot「${firstBad.username ? '@' + firstBad.username : firstBad.name}」核验或更换新 Token 恢复托管`,
        run: () => {
          store.botsPresetAction = { botId: firstBad.id }
          emit('select-tab', 'bots')
        },
      })
    }
    for (const bot of store.managedBots) {
      const handle = bot.username ? `@${bot.username}` : ''
      const tagsPart =
        bot.tags && bot.tags.length > 0 ? ` · ${bot.tags.map((t) => `#${t}`).join(' ')}` : ''
      const modeLabel = bot.polling_running
        ? '长轮询运行中'
        : bot.webhook_url
          ? 'Webhook'
          : '待机'
      list.push({
        id: `bot:${bot.id}`,
        group: '直达托管 Bot',
        title: handle ? `${bot.name} (${handle})` : bot.name,
        desc: `${bot.status} · ${modeLabel} · ${bot.subscriber_count || 0} 订阅者${tagsPart}`,
        run: () => {
          store.botsPresetAction = { botId: bot.id }
          emit('select-tab', 'bots')
        },
      })
    }
  }

  for (const acc of store.accounts) {
    const label = acc.remark ? `${acc.phone} · ${acc.remark}` : acc.phone
    const tagsPart =
      acc.tags && acc.tags.length > 0 ? ` · ${acc.tags.map((t) => `#${t}`).join(' ')}` : ''
    list.push({
      id: `acc:${acc.id}`,
      group: '直达账号聊天记录',
      title: label,
      desc: `${acc.name || acc.username || 'Telegram 账号'} · ${acc.status}${tagsPart}`,
      run: () => {
        store.historyAccountId = acc.id
        emit('select-tab', 'history')
      },
    })
  }

  list.push(
    {
      id: 'act:inbox',
      group: '快捷操作',
      title: '打开全号聚合收件箱',
      desc: '并发汇总多账号未读私聊与 777000 官方验证码，点击卡片就地回复',
      run: () => {
        store.historyOpenInbox = true
        emit('select-tab', 'history')
      },
    },
    {
      id: 'act:followup',
      group: '快捷操作',
      title:
        (store.dashboard?.due_follow_ups || 0) > 0
          ? `打开待回访队列（${store.dashboard?.due_follow_ups} 条已到期）`
          : '打开待回访队列（SLA 等待最久优先）',
      desc: '切入全号聚合收件箱并自动筛选已设定预约回访的客户对话',
      run: () => {
        store.historyOpenInbox = true
        store.historyOpenFollowUp = true
        emit('select-tab', 'history')
      },
    },
    {
      id: 'act:theme',
      group: '快捷操作',
      title: store.theme === 'dark' ? '切换到浅色模式' : '切换到暗色模式',
      desc: '立即切换控制台视觉主题',
      run: () => toggleTheme(),
    },
    {
      id: 'act:refresh',
      group: '快捷操作',
      title: '同步最新数据',
      desc: '重新拉取账号、任务、计划与统计状态',
      run: () => emit('refresh'),
    },
  )

  if (!q) return list.slice(0, 14)
  return list
    .filter(
      (i) =>
        i.title.toLowerCase().includes(q) ||
        i.desc.toLowerCase().includes(q) ||
        i.group.toLowerCase().includes(q),
    )
    .slice(0, 14)
})

watch(
  () => items.value.length,
  (len) => {
    if (len === 0) {
      activeIdx.value = 0
    } else if (activeIdx.value >= len) {
      activeIdx.value = len - 1
    }
  },
)

function runEntry(entry: PaletteEntry) {
  emit('close')
  entry.run()
}

function onKeydown(e: KeyboardEvent) {
  if (e.isComposing || store.confirmDialog) return
  const list = items.value
  if (e.key === 'ArrowDown') {
    e.preventDefault()
    if (list.length > 0) {
      activeIdx.value = (activeIdx.value + 1) % list.length
      scrollActiveIntoView()
    }
  } else if (e.key === 'ArrowUp') {
    e.preventDefault()
    if (list.length > 0) {
      activeIdx.value = (activeIdx.value - 1 + list.length) % list.length
      scrollActiveIntoView()
    }
  } else if (e.key === 'Enter') {
    e.preventDefault()
    const target = list[activeIdx.value] || list[0]
    if (target) runEntry(target)
  }
}
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop !z-[60] !items-start !pt-[11vh]"
    role="dialog"
    aria-modal="true"
    aria-label="全局快捷命令面板"
    @click.self="emit('close')"
  >
    <div class="bezel-outer w-full max-w-xl shadow-[var(--shadow-float)]">
      <div class="bezel-inner overflow-hidden">
        <div class="flex items-center gap-3 border-b border-[var(--line-subtle)] px-4 py-3.5">
          <Search class="h-4.5 w-4.5 shrink-0 text-[var(--accent)]" />
          <input
            ref="inputRef"
            v-model="query"
            class="w-full bg-transparent text-[14px] text-[var(--ink)] outline-none placeholder:text-[var(--muted)]"
            placeholder="搜索功能页面、自动回复规则、预设、账号或 #分组标签…"
            @input="activeIdx = 0"
            @keydown="onKeydown"
          />
          <button
            v-if="query"
            type="button"
            class="shrink-0 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
            title="清除搜索词"
            @click="query = ''; activeIdx = 0; inputRef?.focus()"
          >
            <X class="h-3.5 w-3.5" />
          </button>
          <kbd class="mono shrink-0 rounded-full border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-2 py-0.5 text-[10px] font-semibold text-[var(--muted)]">
            ESC
          </kbd>
        </div>
        <div ref="listRef" role="listbox" class="max-h-88 overflow-y-auto p-2">
          <div v-if="items.length === 0" class="py-10 text-center text-xs text-[var(--muted)]">
            没有匹配的页面、账号或操作
          </div>
          <button
            v-for="(item, idx) in items"
            :key="item.id"
            type="button"
            role="option"
            :data-palette-idx="idx"
            :aria-selected="idx === activeIdx"
            class="flex w-full items-center justify-between gap-3 rounded-[10px] px-3.5 py-2.5 text-left transition-all duration-150"
            :class="
              idx === activeIdx
                ? 'bg-[var(--accent-soft)] text-[var(--ink)] ring-1 ring-[var(--accent-ring)]'
                : 'text-[var(--ink)] hover:bg-[var(--surface-alt)]'
            "
            @mouseenter="activeIdx = idx"
            @click="runEntry(item)"
          >
            <div class="min-w-0 flex-1">
              <div
                class="truncate text-[13px] font-semibold"
                :class="idx === activeIdx ? 'text-[var(--accent)]' : 'text-[var(--ink)]'"
              >
                {{ item.title }}
              </div>
              <div class="truncate text-[11.5px] text-[var(--muted)]">
                {{ item.desc }}
              </div>
            </div>
            <span
              class="shrink-0 rounded-full border px-2 py-0.5 text-[10.5px] font-medium"
              :class="
                idx === activeIdx
                  ? 'border-[var(--accent-ring)] bg-[var(--surface)] text-[var(--accent)]'
                  : 'border-[var(--line-subtle)] bg-[var(--surface-alt)] text-[var(--muted)]'
              "
            >
              {{ item.group }}
            </span>
          </button>
        </div>
        <div class="flex items-center justify-between border-t border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-2 text-[11px] text-[var(--muted)]">
          <span>↑ ↓ 切换条目 · Enter 确认执行</span>
          <span class="inline-flex items-center gap-1.5 mono">
            <AspLogoMark size="xs" />
            <span>Asp Command</span>
          </span>
        </div>
      </div>
    </div>
  </div>
</template>
