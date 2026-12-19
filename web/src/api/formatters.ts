/**
 * 控制台通用展示格式化工具（账号标签、代理连接摘要、任务中文名称与状态徽章样式映射）。
 */

import type { AccountConnection, AccountRecord, TaskKind, UserRole } from './types'

/** 格式化账号展示标签：优先附加【备注】便于运维快速辨识。 */
export function accountLabel(a: AccountRecord): string {
  return a.remark?.trim() ? `${a.phone} 【${a.remark.trim()}】` : a.phone
}

/** 格式化账号网络连接模式摘要。 */
export function connectionLabel(c: AccountConnection): string {
  if (c.mode === 'global') return '跟随全局'
  if (c.mode === 'direct') return '直连'
  if (!c.addr?.trim() || !c.port) return '连接配置无效'
  return `${c.proxy_type.toUpperCase()} · ${c.addr}:${c.port}`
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
  }
  return m[k] || k
}

/** 将 RBAC 角色代码转换为中文展示名称。 */
export function roleLabel(role?: UserRole | string | null): string {
  if (role === 'operator') return '运营员'
  if (role === 'support') return '仅客服回复'
  return '超级管理员'
}

/** 根据任务或账号中文状态文本返回对应的语义徽章样式类。 */
export function statusBadgeClass(status: string): string {
  if (['可用', '正常', '成功', '已完成', '已静音并归档'].includes(status)) return 'badge-green'
  if (['执行中', '发送中', '加入中', '准备中', '正在停止', '限流等待', '慢速等待'].includes(status))
    return 'badge-blue'
  if (['跳过', '慢速延后', '待审核', '已停止', '已中断，待继续', '待核实', '完成（有失败）', '未检测'].includes(status))
    return 'badge-amber'
  if (
    [
      '失败',
      '双向受限',
      '永久受限',
      '登录失效',
      '异常结束',
      '结果未知',
      '未通过',
      '限流停止',
      '账号异常停止',
      '连接异常停止',
      '失败停止',
    ].includes(status)
  )
    return 'badge-red'
  return 'badge-gray'
}
