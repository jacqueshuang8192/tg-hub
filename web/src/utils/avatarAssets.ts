/**
 * Asp 全站精工 3D 工作室头像与视觉资源注册表。
 *
 * 所有 WebP 资源通过 Vite 静态导入自动带内容哈希打包进 `web/dist/assets/`，
 * 由后端 `rust-embed` 原生下发并启用长缓存；所有实体（用户/客户/账号/Bot/群组/频道/角色）
 * 均按稳定哈希映射到固定图像，彻底告别单调的纯文字首字母占位方块。
 */

import avatarUser01 from '../assets/avatars/user-01.webp'
import avatarUser02 from '../assets/avatars/user-02.webp'
import avatarUser03 from '../assets/avatars/user-03.webp'
import avatarUser04 from '../assets/avatars/user-04.webp'
import avatarUser05 from '../assets/avatars/user-05.webp'
import avatarUser06 from '../assets/avatars/user-06.webp'
import avatarAdmin from '../assets/avatars/admin.webp'
import avatarBot01 from '../assets/avatars/bot-01.webp'
import avatarBot02 from '../assets/avatars/bot-02.webp'
import avatarGroup from '../assets/avatars/group.webp'
import avatarChannel from '../assets/avatars/channel.webp'
import avatarOfficial from '../assets/avatars/official.webp'
import avatarSaved from '../assets/avatars/saved.webp'

export type EntityAvatarKind =
  | 'user'
  | 'group'
  | 'channel'
  | 'bot'
  | 'official'
  | 'saved'
  | 'admin'
  | 'role_inviter'
  | 'role_engager'
  | 'role_collector'

const USER_AVATARS = [
  avatarUser01,
  avatarUser02,
  avatarUser03,
  avatarUser04,
  avatarUser05,
  avatarUser06,
] as const

const BOT_AVATARS = [avatarBot01, avatarBot02] as const

/** 稳定 FNV-1a 哈希：确保同一个 ID / 手机号 / 用户名在所有页面与刷新前后始终映射到同一张头像。 */
function stableSeedHash(seed?: string | number | null): number {
  if (typeof seed === 'number' && Number.isFinite(seed)) {
    let x = Math.abs(Math.trunc(seed)) >>> 0
    x = ((x >>> 16) ^ x) * 0x45d9f3b
    x = ((x >>> 16) ^ x) * 0x45d9f3b
    x = (x >>> 16) ^ x
    return x >>> 0
  }
  const s = String(seed ?? '').trim()
  if (!s) return 0
  let h = 2166136261
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i)
    h = Math.imul(h, 16777619)
  }
  return h >>> 0
}

/** 按实体类型与稳定种子返回对应的生成头像资源路径。 */
export function resolveEntityAvatarUrl(
  kind: EntityAvatarKind = 'user',
  seed?: string | number | null,
): string {
  switch (kind) {
    case 'official':
      return avatarOfficial
    case 'saved':
      return avatarSaved
    case 'group':
    case 'role_inviter':
      return avatarGroup
    case 'channel':
    case 'role_collector':
      return avatarChannel
    case 'admin':
      return avatarAdmin
    case 'bot':
      return BOT_AVATARS[stableSeedHash(seed) % BOT_AVATARS.length]
    case 'role_engager':
      return avatarUser04
    case 'user':
    default:
      return USER_AVATARS[stableSeedHash(seed) % USER_AVATARS.length]
  }
}

/** 将 Telegram 对话元数据（官方 777000 / 收藏夹 / 群聊 / 频道 / 机器人 / 私聊）映射为对应头像类型。 */
export function resolveDialogAvatarKind(d: {
  is_official?: boolean
  is_self?: boolean
  dialog_type?: string
}): EntityAvatarKind {
  if (d.is_official) return 'official'
  if (d.is_self) return 'saved'
  if (d.dialog_type === 'group') return 'group'
  if (d.dialog_type === 'channel') return 'channel'
  if (d.dialog_type === 'bot') return 'bot'
  return 'user'
}

/** 将账号角色类型映射为对应的视觉角色头像类型。 */
export function resolveRoleAvatarKind(roleType?: string | null): EntityAvatarKind {
  if (roleType === 'inviter') return 'role_inviter'
  if (roleType === 'engager') return 'role_engager'
  return 'role_collector'
}

/** 供「批量改资料」一键导入的内置 512×512 精工头像素材包。 */
export interface BuiltinAvatarPreset {
  id: string
  label: string
  url: string
}

export const BUILTIN_PROFILE_AVATAR_PRESETS: ReadonlyArray<BuiltinAvatarPreset> = [
  { id: 'studio-tech', label: '极客男 · 翡翠雾', url: avatarUser01 },
  { id: 'studio-designer', label: '设计师 · 暖陶砂', url: avatarUser02 },
  { id: 'studio-creative', label: '主理人 · 雾蓝灰', url: avatarUser03 },
  { id: 'studio-consultant', label: '客服顾问 · 淡紫珠', url: avatarUser04 },
  { id: 'studio-engineer', label: '工程师 · 桉树青', url: avatarUser05 },
  { id: 'studio-exec', label: '商务总监 · 暖杏瓷', url: avatarUser06 },
  { id: 'studio-commander', label: '品牌官 · 暖白瓷', url: avatarAdmin },
]

/** 登录展板与空状态插画组合共用的核心视觉素材集合。 */
export const STUDIO_VISUAL_ASSETS = {
  user01: avatarUser01,
  user02: avatarUser02,
  user03: avatarUser03,
  user04: avatarUser04,
  user05: avatarUser05,
  user06: avatarUser06,
  admin: avatarAdmin,
  bot01: avatarBot01,
  bot02: avatarBot02,
  group: avatarGroup,
  channel: avatarChannel,
  official: avatarOfficial,
  saved: avatarSaved,
} as const
