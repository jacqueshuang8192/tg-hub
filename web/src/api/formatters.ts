/**
 * 控制台通用展示格式化工具（账号标签、代理连接摘要、任务中文名称与状态徽章样式映射）。
 */

import type {
  AccountConnection,
  AccountDailyQuotaSummary,
  AccountRecord,
  AppSettings,
  TaskKind,
  TaskRecord,
  UserRole,
} from './types'

/** 格式化账号展示标签：优先附加【备注】便于运维快速辨识。 */
export function accountLabel(a: AccountRecord): string {
  return a.remark?.trim() ? `${a.phone} 【${a.remark.trim()}】` : a.phone
}

/** 格式化账号网络连接模式摘要。 */
export function connectionLabel(c: AccountConnection): string {
  if (c.mode === 'global') return '跟随全局'
  if (c.mode === 'direct') return '直连'
  if (!c.addr?.trim() || !c.port) return '连接配置无效'
  const user = (c.username || '').trim()
  return user
    ? `${c.proxy_type.toUpperCase()} · ${user}@${c.addr}:${c.port}`
    : `${c.proxy_type.toUpperCase()} · ${c.addr}:${c.port}`
}

/**
 * 构造与后端 `format_proxy_endpoint_key` 严格一致的独立代理出口键（不含密码）。
 * - 区分同网关不同用户名的住宅/粘性会话出口，避免驾驶舱与账号页误判多号共 IP 扣分。
 */
export function formatProxyEndpointKey(
  c: Pick<AccountConnection, 'mode' | 'proxy_type' | 'addr' | 'port' | 'username'>,
): string {
  if (c.mode !== 'proxy' || !c.addr?.trim() || !c.port || c.port <= 0) return ''
  const host = c.addr.trim().toLowerCase()
  const user = (c.username || '').trim()
  return user ? `${c.proxy_type}://${user}@${host}:${c.port}` : `${c.proxy_type}://${host}:${c.port}`
}

/**
 * 解析账号当前实际生效的代理出口键（与后端 `proxy_overloads` / `count_overloaded_proxy_endpoints` 100% 同口径）：
 * - 独立代理：返回 `formatProxyEndpointKey(c)`；
 * - 跟随全局且全局代理模式启用时：返回 `${global_key} (全局)`；
 * - 直连或代理配置不完整时返回空字符串。
 */
export function resolveAccountProxyEndpointKey(
  c: AccountConnection,
  settings?: AppSettings | null,
): string {
  if (c.mode === 'proxy') return formatProxyEndpointKey(c)
  if (
    c.mode === 'global' &&
    settings?.proxy_mode === 'proxy' &&
    settings.proxy_host?.trim() &&
    settings.proxy_port > 0
  ) {
    const base = formatProxyEndpointKey({
      mode: 'proxy',
      proxy_type: settings.proxy_type,
      addr: settings.proxy_host,
      port: settings.proxy_port,
      username: settings.proxy_user || '',
    })
    return base ? `${base} (全局)` : ''
  }
  return ''
}

/**
 * 统计活跃账号（自动排除「登录失效」「疑似冻结」）在各代理出口上的共享密度，
 * 与后端驾驶舱超载 IP 统计及一键体检保持严格同口径。
 */
export function computeActiveProxyDensity(
  accounts: AccountRecord[],
  settings?: AppSettings | null,
): Map<string, number> {
  const counts = new Map<string, number>()
  for (const a of accounts) {
    if (isAccountUnavailable(a.status)) continue
    const ep = resolveAccountProxyEndpointKey(a.connection, settings)
    if (ep) counts.set(ep, (counts.get(ep) || 0) + 1)
  }
  return counts
}

/** 将后端任务类型枚举转换为中文展示名称。 */
export function taskKindName(k: TaskKind): string {
  const m: Record<TaskKind, string> = {
    login_check: '登录检测',
    restriction_check: '双向检测',
    username_check: '用户名检测',
    profile_edit: '批量修改资料',
    join_groups: '批量加群',
    leave_groups: '批量退群',
    mute_archive: '静音归档',
    broadcast: '批量群发',
    direct_batch: '批量单发',
    direct_watch: '检测私发',
    direct_keyword: '关键词检测',
    direct_list: '名单私发',
    auto_reply: '私聊自动回复',
    warmup: '自动养号',
    proxy_check: '代理池巡检',
    security_harden: '批量安全加固',
    channel_relay: '频道实时搬运',
    invite_group: '批量拉人进群',
    post_engage: '定向帖子互动',
    spam_appeal: 'SpamBot申诉',
    clean_dialogs: '清理历史会话',
    sync_groups: '同步群缓存',
    role_engage: '角色活跃气氛',
    role_digest: '每日信息收集',
    phone_resolve: '手机号转 TG UID',
  }
  return m[k] || k
}

/** 账号角色类型的中文展示名称、短标签与徽章语义色映射。 */
export function accountRoleTypeMeta(roleType?: string | null): {
  label: string
  shortLabel: string
  badgeClass: string
  desc: string
} {
  switch (roleType) {
    case 'inviter':
      return {
        label: '拉群专员',
        shortLabel: '拉群',
        badgeClass: 'badge-blue',
        desc: '按名单或 CRM 线索标签分批拉人进目标群组，内置日限额与热备替补保护',
      }
    case 'engager':
      return {
        label: '气氛活跃员',
        shortLabel: '活跃',
        badgeClass: 'badge-amber',
        desc: '读取群近期上下文，结合 AI 拟人接话、Spintax 话术池与 Emoji 表态错峰暖群',
      }
    case 'collector':
      return {
        label: '每日信息收集员',
        shortLabel: '资讯',
        badgeClass: 'badge-green',
        desc: '聚合 RSS / 网页 / Telegram 频道最新资讯，AI 提炼每日简报并自动发布至目标群',
      }
    default:
      return {
        label: roleType || '自定义角色',
        shortLabel: '角色',
        badgeClass: 'badge-gray',
        desc: '自定义账号角色自动化方案',
      }
  }
}

/** 将 RBAC 角色代码转换为中文展示名称。 */
export function roleLabel(role?: UserRole | string | null): string {
  if (role === 'operator') return '运营员'
  if (role === 'support') return '仅客服回复'
  return '超级管理员'
}

/** 判断账号是否处于登录失效或疑似冻结状态（不可用于发送、抓取、收件箱扫描或定时调度）。 */
export function isAccountUnavailable(status?: string | null): boolean {
  return status === '登录失效' || status === '疑似冻结'
}

/** 统一判定账号受限状态（与后端 `is_restricted_account_status` 100% 同口径）。 */
export function isAccountRestricted(status?: string | null): boolean {
  const s = (status || '').trim()
  return s === '双向受限' || s === '永久受限' || s === '受限' || s === '限时受限'
}

/** 判断账号是否处于可到期自动复检的临时受限状态（排除永久受限）。 */
export function isAccountTempRestricted(status?: string | null): boolean {
  const s = (status || '').trim()
  return s === '双向受限' || s === '受限' || s === '限时受限'
}

/** 统一前端账号关键词匹配（覆盖手机号、姓名、@用户名、备注与分组标签，兼容 `#标签` 前缀）。 */
export function matchesAccountQuery(a: AccountRecord, rawQuery: string): boolean {
  const q = rawQuery.trim().toLowerCase()
  if (!q) return true
  const tagQ = q.replace(/^#/, '')
  return (
    a.phone.toLowerCase().includes(q) ||
    a.name.toLowerCase().includes(q) ||
    a.username.toLowerCase().includes(q) ||
    a.remark.toLowerCase().includes(q) ||
    (a.tags || []).some((t) => t.toLowerCase().includes(tagQ || q))
  )
}

/** 判断任务当前是否处于运行或停止过渡态。 */
export function isTaskRunning(status?: string | null): boolean {
  return status === '执行中' || status === '正在停止'
}

/** 判断任务当前状态是否允许点击「继续 / 恢复」（已完成与运行中任务隐藏恢复按钮，避免误触）。 */
export function canResumeTask(task: Pick<TaskRecord, 'status'>): boolean {
  return !isTaskRunning(task.status) && task.status !== '已完成'
}

const NON_RETRYABLE_TASK_KINDS = new Set<TaskKind>([
  'auto_reply',
  'direct_watch',
  'direct_keyword',
  'channel_relay',
  'mute_archive',
  'proxy_check',
])

const RETRYABLE_TASK_ITEM_STATES = new Set([
  '失败',
  '未完成',
  '未通过',
  '检测失败',
  '连接失败',
  '连接超时',
])

/** 判断单条任务子项状态是否属于后端 `retry_failed_task` 允许重跑的明确失败态（结果未知与终态受限结论永不误重跑）。 */
export function isRetryableTaskItemState(state?: string | null): boolean {
  return Boolean(state && RETRYABLE_TASK_ITEM_STATES.has(state))
}

/** 判断任务是否具备「仅重跑失败项」条件（严格对齐后端 retry_failed_task：仅「完成（有失败）」、含失败项、排除常驻监听/无限循环群发与全量扫描任务）。 */
export function canRetryFailedTask(
  task: Pick<TaskRecord, 'kind' | 'status' | 'failed'> & { config?: Record<string, any> },
): boolean {
  if (task.status !== '完成（有失败）') return false
  if ((task.failed ?? 0) <= 0) return false
  if (NON_RETRYABLE_TASK_KINDS.has(task.kind)) return false
  if (task.kind === 'broadcast' && Number(task.config?.rounds ?? 1) === 0) return false
  return true
}

/** 根据任务或账号中文状态文本返回对应的语义徽章样式类。 */
export function statusBadgeClass(status: string): string {
  if (['可用', '正常', '成功', '已完成', '已静音并归档'].includes(status)) return 'badge-green'
  if (['执行中', '发送中', '加入中', '准备中', '正在停止', '限流等待', '慢速等待'].includes(status))
    return 'badge-blue'
  if (
    [
      '跳过',
      '慢速延后',
      '配额暂停',
      '已达每日上限',
      '待审核',
      '已停止',
      '已中断，待继续',
      '未完成',
      '部分完成',
      '连接超时',
      '待核实',
      '完成（有失败）',
      '未检测',
    ].includes(status)
  )
    return 'badge-amber'
  if (
    [
      '失败',
      '双向受限',
      '永久受限',
      '受限',
      '限时受限',
      '登录失效',
      '疑似冻结',
      '连接失败',
      '检测失败',
      '异常结束',
      '结果未知',
      '未通过',
      '限流停止',
      '账号异常停止',
      'Token异常',
      '连接异常',
      '连接异常停止',
      '失败停止',
    ].includes(status)
  )
    return 'badge-red'
  return 'badge-gray'
}

/**
 * 清洗投票选项列表并精准重映射 Quiz 正确答案索引：
 * 若用户在中间留空了选项输入框，保证 `correctIndex` 仍指向用户实际勾选的那条非空选项（若勾选的是空行则返回 `null`），
 * 彻底杜绝过滤空选项后正确答案静默偏移到下一项或触发后端 400。
 */
export function remapQuizCorrectOption(
  rawOptions: string[],
  selectedRawIndex: number,
): { options: string[]; correctIndex: number | null } {
  const options: string[] = []
  let correctIndex: number | null = null
  for (let i = 0; i < rawOptions.length; i += 1) {
    const trimmed = String(rawOptions[i] ?? '').trim()
    if (!trimmed) continue
    if (i === selectedRawIndex) {
      correctIndex = options.length
    }
    options.push(trimmed)
  }
  return { options, correctIndex }
}

/** 删除第 `removedIndex` 个投票选项输入框后，同步修正 Quiz 选中索引（前项删除时自动前移，删中本身则归零）。 */
export function adjustQuizCorrectOnRemove(
  currentIndex: number,
  removedIndex: number,
  nextLength: number,
): number {
  if (nextLength <= 0) return 0
  if (removedIndex < currentIndex) return Math.max(0, currentIndex - 1)
  if (removedIndex === currentIndex || currentIndex >= nextLength) return 0
  return currentIndex
}

export interface AccountHealthAssessment {
  score: number
  grade: '优秀' | '良好' | '预警' | '高危'
  badgeClass: string
  reasons: string[]
}

/**
 * 综合评估单个 Telegram 账号的健康度评分（0–100）：
 * 涵盖登录态、@SpamBot 双向受限态、同代理 IP 拥挤度、今日日配额消耗率与资料完善度。
 */
export function computeAccountHealthScore(
  a: AccountRecord,
  proxyShareCount = 0,
  quota?: AccountDailyQuotaSummary | null,
): AccountHealthAssessment {
  let score = 100
  const reasons: string[] = []

  if (a.status === '登录失效') {
    score -= 65
    reasons.push('登录失效 (-65)')
  } else if (a.status === '疑似冻结') {
    score -= 65
    reasons.push('疑似冻结 (-65)')
  } else if (['连接失败', '连接超时', '检测失败'].includes(a.status)) {
    score -= 40
    reasons.push(`${a.status} (-40)`)
  } else if (a.status === '未检测') {
    score -= 12
    reasons.push('尚未做登录检测 (-12)')
  }

  if (a.restriction_status === '永久受限') {
    score -= 55
    reasons.push('永久受限 (-55)')
  } else if (isAccountTempRestricted(a.restriction_status)) {
    score -= 35
    reasons.push(`${a.restriction_status} (-35)`)
  } else if (!a.restriction_status || a.restriction_status === '未检测') {
    score -= 5
    reasons.push('未检测双向状态 (-5)')
  }

  if (proxyShareCount >= 5) {
    score -= 20
    reasons.push(`同代理 IP 共享 ≥5 号（×${proxyShareCount}）(-20)`)
  } else if (proxyShareCount >= 3) {
    score -= 8
    reasons.push(`同代理 IP 共享 ${proxyShareCount} 号 (-8)`)
  }

  if (quota) {
    const ratios: number[] = []
    if (quota.direct_limit && quota.direct_limit > 0) ratios.push(quota.direct_sent / quota.direct_limit)
    if (quota.broadcast_limit && quota.broadcast_limit > 0)
      ratios.push(quota.broadcast_sent / quota.broadcast_limit)
    if (quota.join_limit && quota.join_limit > 0) ratios.push(quota.group_joins / quota.join_limit)
    if (quota.invite_limit && quota.invite_limit > 0)
      ratios.push((quota.group_invites || 0) / quota.invite_limit)
    const maxRatio = ratios.length > 0 ? Math.max(...ratios) : 0
    if (maxRatio >= 1) {
      score -= 15
      reasons.push('今日配额已触顶 (-15)')
    } else if (maxRatio >= 0.8) {
      score -= 8
      reasons.push('今日配额已用 ≥80% (-8)')
    }
  }

  if (!a.username?.trim()) {
    score -= 5
    reasons.push('未设置公开 @用户名 (-5)')
  }

  const clamped = Math.max(0, Math.min(100, score))
  if (clamped >= 85) {
    return {
      score: clamped,
      grade: '优秀',
      badgeClass: 'badge-green',
      reasons: reasons.length ? reasons : ['状态健康，可放心参与高频调度'],
    }
  }
  if (clamped >= 65) {
    return { score: clamped, grade: '良好', badgeClass: 'badge-blue', reasons }
  }
  if (clamped >= 45) {
    return { score: clamped, grade: '预警', badgeClass: 'badge-amber', reasons }
  }
  return { score: clamped, grade: '高危', badgeClass: 'badge-red', reasons }
}

/**
 * 构建热备替补池（`standby_tag`）下拉选项列表。
 *
 * 在账号标签隔离模式下（非 `admin` 且存在 `allowedTags`），仅暴露授权白名单内的标签，
 * 避免多标签账号上的其他标签出现在下拉中并在提交时触发后端 403。
 */
export function buildStandbyTagOptions(
  accounts: AccountRecord[],
  role: string = 'admin',
  allowedTags: string[] = [],
  emptyLabel = '不启用热备接管',
): { value: string; label: string }[] {
  const safeTags = Array.isArray(allowedTags) ? allowedTags : []
  const isScoped = role !== 'admin' && safeTags.length > 0
  const allowedLower = isScoped
    ? new Set(safeTags.map((t) => t.trim().toLowerCase()).filter(Boolean))
    : null
  const counts = new Map<string, number>()
  for (const a of accounts || []) {
    if (a.status !== '可用' || isAccountRestricted(a.restriction_status)) continue
    for (const tg of a.tags || []) {
      const clean = tg.trim()
      if (!clean) continue
      if (allowedLower && !allowedLower.has(clean.toLowerCase())) continue
      counts.set(clean, (counts.get(clean) || 0) + 1)
    }
  }
  return [
    { value: '', label: emptyLabel },
    ...Array.from(counts.entries())
      .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
      .map(([tg, cnt]) => ({ value: tg, label: `热备池 #${tg} (${cnt} 可用号)` })),
  ]
}

/**
 * 统计指定热备标签池中当前「未在任务内占用」的健康替补账号余量，
 * 用于在群发 / 私信 / 搬运 / 自动回复等视图实时预警热备池已枯竭（避免误选全部已被当前任务占用的标签）。
 */
export function countStandbyReserveAccounts(
  accounts: AccountRecord[],
  standbyTag: string,
  activeAccountIds: Iterable<string>,
): { tag: string; totalHealthy: number; unassignedHealthy: number; depleted: boolean } {
  const clean = (standbyTag || '').trim().replace(/^#+/, '').trim()
  if (!clean) {
    return { tag: '', totalHealthy: 0, unassignedHealthy: 0, depleted: false }
  }
  const lower = clean.toLowerCase()
  const activeSet = new Set(activeAccountIds)
  let totalHealthy = 0
  let unassignedHealthy = 0
  for (const a of accounts) {
    if (a.status !== '可用' || isAccountRestricted(a.restriction_status)) continue
    const hit = (a.tags || []).some((t) => t.trim().replace(/^#+/, '').trim().toLowerCase() === lower)
    if (!hit) continue
    totalHealthy += 1
    if (!activeSet.has(a.id)) unassignedHealthy += 1
  }
  return {
    tag: clean,
    totalHealthy,
    unassignedHealthy,
    depleted: unassignedHealthy === 0,
  }
}

const TG_SUPPORTED_HTML_TAGS = new Set([
  'b',
  'strong',
  'i',
  'em',
  'u',
  'ins',
  's',
  'strike',
  'del',
  'span',
  'tg-spoiler',
  'a',
  'tg-emoji',
  'code',
  'pre',
  'blockquote',
])

const TG_UNSUPPORTED_HTML_TAGS = new Set([
  'br',
  'p',
  'div',
  'h1',
  'h2',
  'h3',
  'h4',
  'h5',
  'h6',
  'ul',
  'ol',
  'li',
  'img',
  'hr',
  'table',
  'tr',
  'td',
  'font',
])

/**
 * 校验 Telegram HTML 富文本模式下标签合法性与闭合配对：
 * 提前拦截未闭合标签、错位闭合标签以及 Telegram 严格拒绝的 `<br>` / `<p>` / `<div>` 等网页标签，
 * 避免批量群发/Bot 广播全量触发 `can't parse entities` 报错。
 */
export function checkTelegramHtmlTagBalance(rawText: string): string {
  const src = rawText || ''
  if (!src.includes('<')) return ''
  const tagRe = /<(\/?)([a-zA-Z][a-zA-Z0-9-]*)(?:\s[^<>]*)?(\/?)>/g
  const stack: string[] = []
  let m: RegExpExecArray | null
  while ((m = tagRe.exec(src)) !== null) {
    const isClose = m[1] === '/'
    const name = m[2].toLowerCase()
    const isSelfClose = m[3] === '/'
    if (TG_UNSUPPORTED_HTML_TAGS.has(name)) {
      return `Telegram HTML 不支持 <${name}> 网页标签，请改用纯换行或 Telegram 支持的标签（<b> / <i> / <a> / <code> / <tg-spoiler>）`
    }
    if (!TG_SUPPORTED_HTML_TAGS.has(name) || isSelfClose) continue
    if (!isClose) {
      stack.push(name)
    } else {
      if (stack.length === 0) {
        return `HTML 语法提醒：存在多余的闭合标签 </${name}>，Telegram HTML 模式将拒发`
      }
      const top = stack[stack.length - 1]
      if (top !== name) {
        return `HTML 标签嵌套错位：期望闭合 </${top}> 却遇到 </${name}>，请检查配对`
      }
      stack.pop()
    }
  }
  if (stack.length > 0) {
    const unclosed = stack.map((t) => `<${t}>`).join('、')
    return `HTML 语法提醒：存在未闭合标签 ${unclosed}，请补齐闭合标签后再发送`
  }
  return ''
}

/** 判断批量代理输入行是否为空行或注释行（兼容 `#` 与 `//`）。 */
export function isProxyCommentOrBlank(line: string): boolean {
  const s = line.trim()
  return !s || s.startsWith('#') || s.startsWith('//')
}

/**
 * 从单行代理文本中提取归一化的 `host:port` 指纹，与后端 `parse_proxy_lines` 保持格式同步：
 * 支持 `scheme://user:pass@host:port`、`scheme://host:port:user:pass`、`host:port:user:pass`、
 * `host:port|user:pass`、`host:port;user:pass`、`host:port user:pass`、IPv6 `[::1]:1080`、
 * 以及常见序号前缀/外层引号/行尾逗号分号。
 */
export function extractProxyEndpointKey(line: string): string | null {
  let s = line.trim()
  if (isProxyCommentOrBlank(s)) return null
  s = s.replace(/^(?:[-*•·]\s+|\d{1,4}(?:\.\s+|\)\s+|[、）]\s*))/, '').replace(/[,;]+$/, '').trim()
  if (
    (s.startsWith('"') && s.endsWith('"')) ||
    (s.startsWith("'") && s.endsWith("'")) ||
    (s.startsWith('`') && s.endsWith('`'))
  ) {
    s = s.slice(1, -1).trim()
  }
  if (!s) return null

  const parseHp = (hp: string): string | null => {
    const clean = hp.split(/[/?#]/)[0].trim()
    if (clean.startsWith('[')) {
      const end = clean.indexOf(']:')
      if (end <= 1) return null
      const host = clean.slice(1, end).trim().toLowerCase()
      const port = Number(clean.slice(end + 2).trim())
      return host && Number.isInteger(port) && port >= 1 && port <= 65535 ? `${host}:${port}` : null
    }
    const parts = clean.split(':')
    if (parts.length < 2) return null
    const host = parts[0].trim().toLowerCase()
    const port = Number(parts[1].trim())
    return host && Number.isInteger(port) && port >= 1 && port <= 65535 ? `${host}:${port}` : null
  }

  let body = s
  const schemeMatch = s.match(/^([a-z0-9+.-]+):\/\/(.+)$/i)
  if (schemeMatch) {
    const scheme = schemeMatch[1].toLowerCase()
    if (!['socks5', 'socks5h', 'socks', 'http', 'https'].includes(scheme)) return null
    body = schemeMatch[2].replace(/\/+$/, '')
    // 优先识别 scheme://host:port:user:pass（避免密码内含 @ 时被 URL() 误拆）
    const colon4 = body.match(/^([^:@[\]\s#]+):(\d{1,5}):([^:\s]*):(.+)$/)
    if (colon4 && (colon4[1].includes('.') || colon4[1].toLowerCase() === 'localhost')) {
      const p = Number(colon4[2])
      if (Number.isInteger(p) && p >= 1 && p <= 65535) {
        return `${colon4[1].toLowerCase()}:${p}`
      }
    }
    try {
      const u = new URL(s)
      if (u.hostname && u.port && !u.search && !u.hash) {
        return `${u.hostname.replace(/^\[|\]$/g, '').toLowerCase()}:${u.port}`
      }
    } catch {
      // 含特殊字符密码或非标准分隔符，继续回退解析
    }
  }

  const colon4Bare = body.match(/^([^:@[\]\s#]+):(\d{1,5}):([^:\s]*):(.+)$/)
  if (colon4Bare && (colon4Bare[1].includes('.') || colon4Bare[1].toLowerCase() === 'localhost')) {
    const p = Number(colon4Bare[2])
    if (Number.isInteger(p) && p >= 1 && p <= 65535) {
      return `${colon4Bare[1].toLowerCase()}:${p}`
    }
  }

  const atIdx = body.lastIndexOf('@')
  if (atIdx >= 0) {
    const hp = parseHp(body.slice(atIdx + 1))
    if (hp) return hp
  }
  const sepMatch = body.match(/^([^\s|;]+)[|;\t ]+[^:\s]+:.+$/)
  if (sepMatch) {
    const hp = parseHp(sepMatch[1])
    if (hp) return hp
  }
  return parseHp(body)
}

const TG_RESERVED_PATH_SEGMENTS = new Set([
  'joinchat',
  'addlist',
  'c',
  's',
  'proxy',
  'socks',
  'share',
  'iv',
  'addstickers',
  'addemoji',
  'addtheme',
  'bg',
  'setlanguage',
  'boost',
  'giftcode',
  'contact',
  'login',
  'confirmphone',
  'invoice',
  'nft',
  'www',
])

/**
 * 统一从 `@username`、`t.me/username`、`t.me/s/username`、`telegram.me`、`telegram.dog`、
 * Telegram 官方 `<username>.t.me` 子域链接以及 `tg://resolve?domain=` 深链中提取规范用户名（不含 `@`）。
 * 严格拒绝私有 `+邀请码`、共享文件夹、系统保留路径与非 Telegram 域名。
 */
export function extractTelegramUsername(
  rawToken: string,
  opts?: { strictNoTrailingUnderscore?: boolean },
): string | null {
  let s = rawToken
    .replace(/[\uFEFF\u200B-\u200D\u2060]/g, '')
    .trim()
    .replace(/^["'`(（<\[【「]+|["'`)）>\]】」.!！?？,，;；]+$/g, '')
    .trim()
  if (!s) return null
  const lower = s.toLowerCase()
  if (
    lower.includes('/+') ||
    lower.includes('joinchat/') ||
    lower.includes('addlist/') ||
    lower.includes('/share/') ||
    lower.includes('/proxy?') ||
    lower.includes('/socks?') ||
    lower.includes('/addstickers/') ||
    lower.includes('/addemoji/') ||
    lower.includes('/boost/')
  ) {
    return null
  }
  if (/^tg:\/\/resolve\b/i.test(s)) {
    const qIdx = s.indexOf('?')
    if (qIdx < 0) return null
    const query = s.slice(qIdx + 1).split('#')[0]
    let domain = ''
    for (const pair of query.split('&')) {
      const eq = pair.indexOf('=')
      if (eq < 0) continue
      const k = pair.slice(0, eq).trim().toLowerCase()
      const v = pair.slice(eq + 1).trim()
      if (k === 'domain' && v) {
        domain = v
        break
      }
    }
    if (!domain || domain.startsWith('+')) return null
    s = domain
  } else {
    const hadScheme = s.includes('://')
    if (hadScheme) {
      if (!/^https?:\/\//i.test(s)) return null
      s = s.replace(/^https?:\/\//i, '')
    }
    s = s.replace(/^www\./i, '')
    const domainMatch = s.match(/^(?:t\.me|telegram\.me|telegram\.dog)\/(.+)$/i)
    if (domainMatch) {
      const pathPart = domainMatch[1].split(/[?#]/)[0]
      if (!pathPart || pathPart.startsWith('+')) return null
      const segs = pathPart.split('/').filter(Boolean)
      if (segs.length === 0) return null
      if (segs[0].toLowerCase() === 's') {
        if (segs.length < 2) return null
        s = segs[1]
      } else {
        s = segs[0]
      }
    } else {
      const hostPart = s.split(/[/?#]/)[0]
      const subMatch = hostPart.match(/^([A-Za-z][A-Za-z0-9_]{3,31})\.(?:t\.me|telegram\.me|telegram\.dog)$/i)
      if (subMatch) {
        s = subMatch[1]
      } else if (hadScheme || s.includes('/') || s.startsWith('+')) {
        return null
      }
    }
  }
  s = s.replace(/^@+/, '').trim()
  if (!/^[A-Za-z][A-Za-z0-9_]{3,31}$/.test(s)) return null
  if (opts?.strictNoTrailingUnderscore && (s.endsWith('_') || s.includes('__'))) return null
  if (TG_RESERVED_PATH_SEGMENTS.has(s.toLowerCase())) return null
  return s
}

/**
 * 校验单条 Telegram 帖子/消息链接是否有效（100% 对齐后端 `parse_message_link`）：
 * 支持 `t.me/<user>/<msg>`、`t.me/s/<user>/<msg>`、`t.me/<user>/<topic>/<msg>`、`t.me/c/<id>/<msg>`、
 * `t.me/c/<id>/<topic>/<msg>`、`<user>.t.me/<msg>`、`tg://resolve?domain=...&post=...` 与 `tg://privatepost?channel=...&post=...`。
 */
export function isValidTelegramPostLink(raw: string): boolean {
  const s = raw
    .replace(/[\uFEFF\u200B-\u200D\u2060]/g, '')
    .trim()
    .replace(/^["'`(（<\[【]+|["'`)）>\]】.!！?？,，;；]+$/g, '')
    .trim()
  if (!s || s.length > 2048) return false
  if (/^tg:\/\/privatepost\?/i.test(s)) {
    const q = s.slice(s.indexOf('?') + 1).split('#')[0]
    let chan = ''
    let post = ''
    for (const pair of q.split('&')) {
      const eq = pair.indexOf('=')
      if (eq < 0) continue
      const k = pair.slice(0, eq).trim().toLowerCase()
      const v = pair.slice(eq + 1).trim()
      if (k === 'channel') chan = v
      else if (k === 'post') post = v
    }
    return /^[1-9]\d*$/.test(chan) && /^[1-9]\d*$/.test(post)
  }
  if (/^tg:\/\/resolve\?/i.test(s)) {
    const q = s.slice(s.indexOf('?') + 1).split('#')[0]
    let dom = ''
    let post = ''
    for (const pair of q.split('&')) {
      const eq = pair.indexOf('=')
      if (eq < 0) continue
      const k = pair.slice(0, eq).trim().toLowerCase()
      const v = pair.slice(eq + 1).trim()
      if (k === 'domain') dom = v.replace(/^@+/, '')
      else if (k === 'post') post = v
    }
    return (
      /^[A-Za-z][A-Za-z0-9_]{3,31}$/.test(dom) &&
      !TG_RESERVED_PATH_SEGMENTS.has(dom.toLowerCase()) &&
      /^[1-9]\d*$/.test(post)
    )
  }
  const withoutScheme = s.replace(/^https?:\/\//i, '')
  if (s.includes('://') && !/^https?:\/\//i.test(s)) return false
  const noQuery = withoutScheme.split(/[?#]/)[0]
  // 官方子域格式：<username>.t.me/<msg> 或 <username>.t.me/<topic>/<msg>
  const subM = noQuery.match(
    /^([A-Za-z][A-Za-z0-9_]{3,31})\.(?:t\.me|telegram\.me|telegram\.dog)\/(?:[1-9]\d*\/)?([1-9]\d*)\/?$/i,
  )
  if (subM) {
    return !TG_RESERVED_PATH_SEGMENTS.has(subM[1].toLowerCase())
  }
  // 标准域名格式：t.me/c/<id>[/<topic>]/<msg> 或 t.me/[s/]<user>[/<topic>]/<msg>
  const stdM = noQuery.match(
    /^(?:www\.)?(?:t\.me|telegram\.me|telegram\.dog)\/(.+)$/i,
  )
  if (!stdM) return false
  const path = stdM[1].replace(/\/+$/, '')
  if (/^c\/[1-9]\d*(?:\/[1-9]\d*)?\/[1-9]\d*$/i.test(path)) return true
  const pubM = path.match(/^(?:s\/)?([A-Za-z][A-Za-z0-9_]{3,31})(?:\/[1-9]\d*)?\/[1-9]\d*$/i)
  return Boolean(pubM && !TG_RESERVED_PATH_SEGMENTS.has(pubM[1].toLowerCase()))
}
