/**
 * 消息历史与对话列表纯展示辅助函数。
 *
 * 包含 777000 官方登录验证码提取、日期分组分割线、头像首字母与配色计算、对话类型中文映射及时间格式化。
 */

import type { ChatMessageItem, DialogSummary } from '../api/client'

/** 头像固定莫兰迪深色调色板（按 dialog_id 稳定取模，避免每次渲染闪烁）。 */
const AVATAR_TONES = [
  'bg-[#283548] text-[#eef2f8]',
  'bg-[#2e4a44] text-[#eaf7f3]',
  'bg-[#483b56] text-[#f3eef8]',
  'bg-[#52402b] text-[#faf3e8]',
  'bg-[#274659] text-[#eaf4fa]',
  'bg-[#3c434f] text-[#f1f3f7]',
]

/** 从 Telegram 官方通知（777000）消息正文中自动提取 5-6 位数字登录验证码。 */
export function extractOtpCode(
  m: ChatMessageItem,
  activeDialog: DialogSummary | null,
): string | null {
  const isOfficialMsg = m.sender_id === 777000 || activeDialog?.is_official
  if (!isOfficialMsg || !m.text) return null
  const match =
    m.text.match(/(?:code|验证码|Login code|код)[:：\s]+([0-9]{5,6})\b/i) ||
    m.text.match(/\b([0-9]{5,6})\b/)
  return match ? match[1] : null
}

/** 将 `YYYY-MM-DD` 格式化为聊天流日期分割线（今天 / 昨天 / M月D日 / YYYY年M月D日）。 */
export function formatDayDivider(ymd: string): string {
  if (!ymd || ymd.length < 10) return ymd
  const now = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const today = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`
  const yd = new Date(now.getTime() - 86400000)
  const yesterday = `${yd.getFullYear()}-${pad(yd.getMonth() + 1)}-${pad(yd.getDate())}`
  if (ymd === today) return '今天'
  if (ymd === yesterday) return '昨天'
  const [y, m, d] = ymd.split('-')
  return y === String(now.getFullYear())
    ? `${Number(m)}月${Number(d)}日`
    : `${y}年${Number(m)}月${Number(d)}日`
}

/** 提取对话或发件人名称的 1-2 位缩略首字母，用于无头像时的文字占位徽章。 */
export function initialsOf(name: string): string {
  const cleaned = name.replace(/[^\p{L}\p{N}\s]/gu, '').trim()
  if (!cleaned) return '?'
  const parts = cleaned.split(/\s+/).filter(Boolean)
  if (parts.length >= 2 && /^[A-Za-z0-9]/.test(parts[0]) && /^[A-Za-z0-9]/.test(parts[1])) {
    return (parts[0][0] + parts[1][0]).toUpperCase()
  }
  return Array.from(cleaned).slice(0, 2).join('').toUpperCase()
}

/** 按数字种子返回稳定的头像底色类名。 */
export function avatarTone(seed: number): string {
  const idx = Math.abs(seed) % AVATAR_TONES.length
  return AVATAR_TONES[idx]
}

/** 根据对话属性（官方 777000 / 收藏夹 / 普通对话）返回头像样式。 */
export function dialogAvatarClass(d: DialogSummary): string {
  if (d.is_official) return 'bg-[#0b0c0e] text-white dark:bg-[#2a3142]'
  if (d.is_self) return 'bg-[var(--accent)] text-[var(--accent-ink)]'
  return avatarTone(d.dialog_id)
}

/** 将对话类型映射为简洁中文角标文本。 */
export function dialogTypeLabel(d: DialogSummary): string {
  if (d.is_official) return '官方 777000'
  if (d.is_self) return '收藏夹'
  if (d.dialog_type === 'private') return '私聊'
  if (d.dialog_type === 'group') return '群聊'
  if (d.dialog_type === 'channel') return '频道'
  return '机器人'
}

/** 格式化对话列表右侧简短时间：当天显示 `HH:MM`，跨天显示 `MM-DD`。 */
export function shortTime(full: string): string {
  if (!full) return ''
  const today = new Date()
  const pad = (n: number) => String(n).padStart(2, '0')
  const todayStr = `${today.getFullYear()}-${pad(today.getMonth() + 1)}-${pad(today.getDate())}`
  if (full.startsWith(todayStr)) return full.slice(11, 16)
  return full.slice(5, 10)
}

/** 提取气泡底部 `HH:MM` 发送时间。 */
export function msgClock(full: string): string {
  return full.length >= 16 ? full.slice(11, 16) : full
}

/** 将 CRM 全渠道客户跟进时间线事件类型映射为语义配色圆点与中文标签，在三端（线索池 / 收件箱 / Bot 客服台）统一展示。 */
export function timelineEventMeta(eventType?: string): {
  label: string
  dotClass: string
  badgeClass: string
} {
  const k = (eventType || '').trim().toLowerCase()
  if (k === 'direct_failed') {
    return {
      label: '私信拒收',
      dotClass: 'bg-rose-500',
      badgeClass: 'bg-rose-500/15 text-rose-700 dark:text-rose-300',
    }
  }
  if (k === 'invite_unreachable') {
    return {
      label: '拉群失效',
      dotClass: 'bg-rose-500',
      badgeClass: 'bg-rose-500/15 text-rose-700 dark:text-rose-300',
    }
  }
  if (k === 'invite_already_in_group') {
    return {
      label: '已在目标群',
      dotClass: 'bg-emerald-500',
      badgeClass: 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300',
    }
  }
  if (k === 'invite_privacy_skipped') {
    return {
      label: '隐私待私信',
      dotClass: 'bg-indigo-500',
      badgeClass: 'bg-indigo-500/15 text-indigo-700 dark:text-indigo-300',
    }
  }
  if (k === 'role_invited' || k === 'group_invited') {
    return {
      label: '拉群入群',
      dotClass: 'bg-emerald-500',
      badgeClass: 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300',
    }
  }
  if (k === 'hygiene_merge') {
    return {
      label: '去重合并',
      dotClass: 'bg-violet-500',
      badgeClass: 'bg-violet-500/15 text-violet-700 dark:text-violet-300',
    }
  }
  if (k.startsWith('bot')) {
    return {
      label: 'Bot 互动',
      dotClass: 'bg-sky-500',
      badgeClass: 'bg-sky-500/15 text-sky-700 dark:text-sky-300',
    }
  }
  if (k.includes('status') || k.includes('stage')) {
    return {
      label: '阶段变更',
      dotClass: 'bg-amber-500',
      badgeClass: 'bg-amber-500/15 text-amber-800 dark:text-amber-300',
    }
  }
  if (k === 'note' || k === 'manual') {
    return {
      label: '人工备注',
      dotClass: 'bg-slate-400',
      badgeClass: 'bg-[var(--surface-alt)] text-[var(--muted)]',
    }
  }
  return {
    label: '触达跟进',
    dotClass: 'bg-[var(--accent)]',
    badgeClass: 'bg-[var(--accent-soft)] text-[var(--accent)]',
  }
}
