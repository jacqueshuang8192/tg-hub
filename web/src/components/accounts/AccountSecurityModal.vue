<script setup lang="ts">
/**
 * 账号安全管理弹窗组件（活跃登录设备查看/踢出 + 两步验证 2FA 云密码管理）。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { Ban, BookUser, Camera, Database, Download, Globe, KeyRound, Laptop, Megaphone, Search, ShieldCheck, Trash2, UserPlus } from 'lucide-vue-next'
import {
  accountLabel,
  api,
  type AccountContactItem,
  type AccountLiveProfile,
  type AccountPrivacySnapshot,
  type AccountRecord,
  type ActiveDeviceInfo,
  type BlockedPeerItem,
  type JoinedGroupInfo,
  type ScrapedLead,
  type TwoFaStatus,
  type WebAuthorizationInfo,
} from '../../api/client'
import AppSelect from '../AppSelect.vue'
import { askConfirm, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  account: AccountRecord | null
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const activeTab = ref<'devices' | '2fa' | 'privacy' | 'blocked' | 'contacts'>('devices')
const devicesList = ref<ActiveDeviceInfo[]>([])
const authTtlDays = ref<string>('180')
const savingAuthTtl = ref(false)
const webSessionsList = ref<WebAuthorizationInfo[]>([])
const kickingWebSession = ref(false)
const devicesLoading = ref(false)
const kickingDevice = ref(false)
const AUTH_TTL_OPTIONS = [
  { value: '7', label: '7 天（高安保推荐）' },
  { value: '30', label: '30 天（1 个月）' },
  { value: '90', label: '90 天（3 个月）' },
  { value: '180', label: '180 天（6 个月）' },
  { value: '365', label: '365 天（1 年）' },
]

const blockedList = ref<BlockedPeerItem[]>([])
const blockedTotal = ref(0)
const blockedLoading = ref(false)
const blockedSearch = ref('')
const unblockingPeerId = ref<number | null>(null)
const batchUnblocking = ref(false)
const batchUnblockProgress = ref('')
let blockedSeq = 0

const filteredBlockedList = computed(() => {
  const q = blockedSearch.value.trim().toLowerCase()
  if (!q) return blockedList.value
  return blockedList.value.filter(
    (b) =>
      b.name.toLowerCase().includes(q) ||
      b.username.toLowerCase().includes(q) ||
      (b.phone || '').toLowerCase().includes(q) ||
      String(b.peer_id).includes(q),
  )
})

// 单号实时隐私设置 + 实时个人资料快照与快速编辑
const privacySnap = ref<AccountPrivacySnapshot | null>(null)
const liveProfile = ref<AccountLiveProfile | null>(null)
const showEditProfile = ref(false)
const editProfFirst = ref('')
const editProfLast = ref('')
const editProfUsername = ref('')
const editProfAbout = ref('')
const editProfBdayYear = ref<string>('')
const editProfBdayMonth = ref<string>('')
const editProfBdayDay = ref<string>('')
const savingLiveProfile = ref(false)
const avatarFileInput = ref<HTMLInputElement | null>(null)
const avatarClearOld = ref(true)
const updatingAvatar = ref(false)
const personalChannelChoice = ref<string>('')
const savingPersonalChannel = ref(false)
const accountJoinedGroups = ref<JoinedGroupInfo[]>([])

const accountChannelOptions = computed(() => {
  const out: { value: string; label: string }[] = [{ value: '', label: '不绑定主页展示频道（解绑）' }]
  for (const g of accountJoinedGroups.value) {
    if (!g.is_broadcast) continue
    const handle = g.username ? ` (@${g.username})` : ''
    const tag = g.is_creator ? ' · 群主' : g.can_post ? ' · 可发帖' : ''
    out.push({
      value: String(g.id),
      label: `${g.title}${handle}${tag}`,
    })
  }
  return out
})
const privacyForm = ref<{
  phone_number: string
  chat_invite: string
  last_seen: string
  forwards: string
  profile_photo: string
  archive_and_mute_new_noncontact_peers: boolean
  hide_read_marks: boolean
  new_noncontact_peers_require_premium: boolean
  default_history_ttl_days: string
  account_ttl_days: string
  sensitive_enabled: boolean
  contact_signup_silent: boolean
  noncontact_peers_paid_stars: number
}>({
  phone_number: 'nobody',
  chat_invite: 'contacts',
  last_seen: 'nobody',
  forwards: 'nobody',
  profile_photo: 'all',
  archive_and_mute_new_noncontact_peers: false,
  hide_read_marks: false,
  new_noncontact_peers_require_premium: false,
  default_history_ttl_days: '0',
  account_ttl_days: '180',
  sensitive_enabled: false,
  contact_signup_silent: false,
  noncontact_peers_paid_stars: 0,
})
const privacyLoading = ref(false)
const privacySaving = ref(false)
let privacySeq = 0

const PRIVACY_LEVEL_OPTIONS = [
  { value: 'all', label: '所有人可见' },
  { value: 'contacts', label: '仅联系人' },
  { value: 'nobody', label: '所有人不可见' },
]

const DEFAULT_TTL_OPTIONS = [
  { value: '0', label: '关闭（不自动销毁）' },
  { value: '1', label: '1 天（24 小时）' },
  { value: '7', label: '7 天（1 周）' },
  { value: '30', label: '30 天（1 个月）' },
  { value: '90', label: '90 天（3 个月）' },
]

const ACCOUNT_TTL_OPTIONS = [
  { value: '30', label: '1 个月（30 天 · 易误销）' },
  { value: '90', label: '3 个月（90 天）' },
  { value: '180', label: '6 个月（180 天 · 默认）' },
  { value: '365', label: '12 个月（365 天 · 推荐）' },
  { value: '548', label: '18 个月（548 天 · 防休眠销号）' },
  { value: '730', label: '24 个月（730 天 · 最长保号）' },
]

// 账号原生通讯录（查看 / 导出 CSV / 一键同步至 CRM 线索池）
const contactsList = ref<AccountContactItem[]>([])
const contactsLoading = ref(false)
const contactsSearch = ref('')
const contactsSyncTag = ref('通讯录')
const contactsSyncing = ref(false)
const newContactPhone = ref('')
const newContactName = ref('')
const addingContact = ref(false)
const deletingContactId = ref<number | null>(null)
let contactsSeq = 0

const filteredContacts = computed(() => {
  const q = contactsSearch.value.trim().toLowerCase()
  if (!q) return contactsList.value
  return contactsList.value.filter(
    (c) =>
      c.name.toLowerCase().includes(q) ||
      c.username.toLowerCase().includes(q) ||
      c.phone.toLowerCase().includes(q) ||
      String(c.user_id).includes(q),
  )
})

const twoFaStatus = ref<TwoFaStatus | null>(null)
const twoFaLoading = ref(false)
const twoFaCurPass = ref('')
const twoFaNewPass = ref('')
const twoFaHint = ref('')
const twoFaBusy = ref(false)
const clearingDrafts = ref(false)
let devicesSeq = 0
let twoFaSeq = 0
let isUnmounted = false

const isCurrentAccountUnavailable = computed(
  () =>
    Boolean(props.account) &&
    (props.account!.status === '登录失效' || props.account!.status === '疑似冻结'),
)

watch(
  () => props.account?.id ?? null,
  (accId) => {
    devicesSeq += 1
    twoFaSeq += 1
    blockedSeq += 1
    privacySeq += 1
    contactsSeq += 1
    twoFaCurPass.value = ''
    twoFaNewPass.value = ''
    twoFaHint.value = ''
    blockedSearch.value = ''
    contactsSearch.value = ''
    newContactPhone.value = ''
    newContactName.value = ''
    if (!accId) {
      devicesLoading.value = false
      twoFaLoading.value = false
      blockedLoading.value = false
      privacyLoading.value = false
      contactsLoading.value = false
      return
    }
    activeTab.value = 'devices'
    devicesList.value = []
    webSessionsList.value = []
    twoFaStatus.value = null
    blockedList.value = []
    blockedTotal.value = 0
    privacySnap.value = null
    liveProfile.value = null
    accountJoinedGroups.value = []
    personalChannelChoice.value = ''
    showEditProfile.value = false
    contactsList.value = []
    if (!isCurrentAccountUnavailable.value) {
      loadDevices()
    }
  },
)

onBeforeUnmount(() => {
  isUnmounted = true
  devicesSeq += 1
  twoFaSeq += 1
  blockedSeq += 1
  privacySeq += 1
  contactsSeq += 1
})

/** 查询当前账号的 5 项核心 Telegram 隐私设置及实时个人资料快照。 */
async function loadPrivacy() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++privacySeq
  privacyLoading.value = true
  try {
    const [res, prof, jg] = await Promise.all([
      api.getAccountPrivacy(targetId),
      api.getAccountLiveProfile(targetId).catch(() => null),
      api.getJoinedGroups(targetId).catch(() => null),
    ])
    if (seq !== privacySeq || props.account?.id !== targetId) return
    privacySnap.value = res
    accountJoinedGroups.value = jg?.groups || []
    if (prof) {
      liveProfile.value = prof
      if (!showEditProfile.value) {
        editProfFirst.value = prof.first_name || ''
        editProfLast.value = prof.last_name || ''
        editProfUsername.value = prof.username || ''
        editProfAbout.value = prof.about || ''
        editProfBdayYear.value = prof.birthday?.year ? String(prof.birthday.year) : ''
        editProfBdayMonth.value = prof.birthday ? String(prof.birthday.month) : ''
        editProfBdayDay.value = prof.birthday ? String(prof.birthday.day) : ''
      }
      if (prof.personal_channel_id) {
        const matched = accountJoinedGroups.value.find(
          (g) =>
            g.id === prof.personal_channel_id ||
            String(g.id) === `-100${prof.personal_channel_id}`,
        )
        personalChannelChoice.value = matched ? String(matched.id) : ''
      } else {
        personalChannelChoice.value = ''
      }
    }
    const rawTtl = Number(res.default_history_ttl_days || 0)
    const ttlChoice = ['0', '1', '7', '30', '90'].includes(String(rawTtl))
      ? String(rawTtl)
      : rawTtl > 0
        ? String(rawTtl)
        : '0'
    const rawAccTtl = Number(res.account_ttl_days || 180)
    const accTtlChoice = ['30', '90', '180', '365', '548', '730'].includes(String(rawAccTtl))
      ? String(rawAccTtl)
      : String(Math.max(30, Math.min(730, rawAccTtl)))
    privacyForm.value = {
      phone_number: res.phone_number === 'custom' ? 'contacts' : res.phone_number,
      chat_invite: res.chat_invite === 'custom' ? 'contacts' : res.chat_invite,
      last_seen: res.last_seen === 'custom' ? 'nobody' : res.last_seen,
      forwards: res.forwards === 'custom' ? 'nobody' : res.forwards,
      profile_photo: res.profile_photo === 'custom' ? 'contacts' : res.profile_photo,
      archive_and_mute_new_noncontact_peers: Boolean(res.archive_and_mute_new_noncontact_peers),
      hide_read_marks: Boolean(res.hide_read_marks),
      new_noncontact_peers_require_premium: Boolean(res.new_noncontact_peers_require_premium),
      default_history_ttl_days: ttlChoice,
      account_ttl_days: accTtlChoice,
      sensitive_enabled: Boolean(res.sensitive_enabled),
      contact_signup_silent: Boolean(res.contact_signup_silent),
      noncontact_peers_paid_stars: Math.max(0, Math.min(10000, Number(res.noncontact_peers_paid_stars || 0))),
    }
  } catch (e: any) {
    if (!isUnmounted && seq === privacySeq && props.account?.id === targetId) {
      toast(e?.message || '读取账号隐私设置失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === privacySeq) privacyLoading.value = false
  }
}

function applyMaxPrivacyPreset() {
  privacyForm.value = {
    ...privacyForm.value,
    phone_number: 'nobody',
    chat_invite: 'contacts',
    last_seen: 'nobody',
    forwards: 'nobody',
    profile_photo: 'contacts',
    archive_and_mute_new_noncontact_peers: true,
    hide_read_marks: true,
    account_ttl_days: '548',
    contact_signup_silent: true,
  }
  toast('已填充「防骚扰高隐私」方案（记得点击右侧保存生效）', 'info')
}

function applyBroadcastStealthPreset() {
  privacyForm.value = {
    ...privacyForm.value,
    phone_number: 'nobody',
    chat_invite: 'nobody',
    last_seen: 'nobody',
    forwards: 'nobody',
    profile_photo: 'all',
    archive_and_mute_new_noncontact_peers: true,
    hide_read_marks: true,
    sensitive_enabled: privacySnap.value?.sensitive_can_change === false ? privacyForm.value.sensitive_enabled : true,
    account_ttl_days: '548',
    contact_signup_silent: true,
  }
  toast('已填充「群发/搬运隐身」方案（陌生私聊自动归档 + 解锁敏感频道）', 'info')
}

function applySupportDeskPreset() {
  privacyForm.value = {
    ...privacyForm.value,
    phone_number: 'nobody',
    chat_invite: 'contacts',
    last_seen: 'all',
    forwards: 'contacts',
    profile_photo: 'all',
    archive_and_mute_new_noncontact_peers: false,
    hide_read_marks: false,
    new_noncontact_peers_require_premium: false,
    account_ttl_days: '730',
    contact_signup_silent: true,
    noncontact_peers_paid_stars: 0,
  }
  toast('已填充「客服接单开放」方案（不拦截陌生客户私信 + 24个月最长保号）', 'info')
}

async function submitLiveProfileEdit(clearBirthday = false) {
  if (!props.account || !liveProfile.value || savingLiveProfile.value) return
  const targetId = props.account.id
  const cur = liveProfile.value
  const payload: {
    first_name?: string
    last_name?: string
    about?: string
    username?: string
    birthday?: { clear?: boolean; day?: number; month?: number; year?: number | null }
  } = {}
  const fn = editProfFirst.value.trim()
  const ln = editProfLast.value.trim()
  const ab = editProfAbout.value.trim()
  const un = editProfUsername.value.trim().replace(/^@+/, '')
  const maxBioLen = cur.is_premium ? 140 : 70
  if (fn !== (cur.first_name || '')) {
    if (!fn) return toast('名字（First Name）不能为空', 'error')
    if (fn.length > 64) return toast('名字长度不能超过 64 字符（按 Telegram UTF-16 计数）', 'error')
    payload.first_name = fn
  }
  if (ln !== (cur.last_name || '')) {
    if (ln.length > 64) return toast('姓氏长度不能超过 64 字符（按 Telegram UTF-16 计数）', 'error')
    payload.last_name = ln
  }
  if (ab !== (cur.about || '')) {
    if (ab.length > maxBioLen) {
      return toast(`个人简介不能超过 ${maxBioLen} 字符（按 Telegram UTF-16 计数）`, 'error')
    }
    payload.about = ab
  }
  if (un !== (cur.username || '')) payload.username = un
  if (clearBirthday) {
    payload.birthday = { clear: true }
  } else {
    const bm = editProfBdayMonth.value.trim()
    const bd = editProfBdayDay.value.trim()
    const by = editProfBdayYear.value.trim()
    if (bm || bd || by) {
      const mNum = Number(bm)
      const dNum = Number(bd)
      let yNum: number | null = null
      if (by) {
        const parsedY = Number(by)
        const maxYear = Math.max(2025, new Date().getFullYear())
        if (!Number.isInteger(parsedY) || parsedY < 1900 || parsedY > maxYear) {
          return toast(`生日年份请填写 1900–${maxYear} 之间的整数（或留空隐藏年份）`, 'error')
        }
        yNum = parsedY
      }
      if (!Number.isInteger(mNum) || mNum < 1 || mNum > 12) {
        return toast('生日月份请填写 1–12', 'error')
      }
      const isLeapYear = (y: number) => (y % 4 === 0 && y % 100 !== 0) || y % 400 === 0
      const maxDayInMonth =
        mNum === 2
          ? yNum === null || isLeapYear(yNum)
            ? 29
            : 28
          : [4, 6, 9, 11].includes(mNum)
            ? 30
            : 31
      if (!Number.isInteger(dNum) || dNum < 1 || dNum > maxDayInMonth) {
        return toast(`该月份日期请填写 1–${maxDayInMonth}`, 'error')
      }
      const changed =
        !cur.birthday ||
        cur.birthday.month !== mNum ||
        cur.birthday.day !== dNum ||
        (cur.birthday.year ?? null) !== yNum
      if (changed) {
        payload.birthday = { month: mNum, day: dNum, year: yNum }
      }
    }
  }
  if (
    payload.first_name === undefined &&
    payload.last_name === undefined &&
    payload.about === undefined &&
    payload.username === undefined &&
    payload.birthday === undefined
  ) {
    return toast('资料内容未发生变化', 'info')
  }
  savingLiveProfile.value = true
  try {
    const res = await api.updateAccountLiveProfile(targetId, payload)
    if (isUnmounted) return
    toast(res.message || '账号资料已同步更新', 'success')
    if (props.account?.id === targetId) {
      showEditProfile.value = false
      await loadPrivacy()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '修改在线资料失败', 'error')
  } finally {
    if (!isUnmounted) savingLiveProfile.value = false
  }
}

async function onSelectLiveAvatar(ev: Event) {
  const input = ev.target as HTMLInputElement
  const file = input.files?.[0]
  input.value = ''
  if (!file || !props.account || updatingAvatar.value) return
  if (file.size > 10 * 1024 * 1024) return toast('头像图片不能超过 10 MB', 'error')
  const targetId = props.account.id
  updatingAvatar.value = true
  try {
    const res = await api.updateAccountAvatar(targetId, file, { clear_old: avatarClearOld.value })
    if (isUnmounted) return
    toast(res.message || '账号头像已更新', 'success')
    if (props.account?.id === targetId) await loadPrivacy()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更换账号头像失败', 'error')
  } finally {
    if (!isUnmounted) updatingAvatar.value = false
  }
}

async function clearAccountAvatars() {
  if (!props.account || updatingAvatar.value) return
  const targetId = props.account.id
  const label = accountLabel(props.account)
  updatingAvatar.value = true
  try {
    const ok = await askConfirm({
      title: '清空历史头像',
      message: `确定删除「${label}」的全部 Telegram 历史头像？`,
      confirmText: '确认清空',
      danger: true,
    })
    if (!ok || isUnmounted || props.account?.id !== targetId) return
    const res = await api.updateAccountAvatar(targetId, null, { remove: true, clear_old: true })
    if (isUnmounted) return
    toast(res.message || '已清空历史头像', 'success')
    if (props.account?.id === targetId) await loadPrivacy()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清除头像失败', 'error')
  } finally {
    if (!isUnmounted) updatingAvatar.value = false
  }
}

async function savePersonalChannel(forceUnbind = false) {
  if (!props.account || savingPersonalChannel.value) return
  const targetId = props.account.id
  const chosenId = forceUnbind ? '' : personalChannelChoice.value
  const matched = chosenId
    ? accountJoinedGroups.value.find((g) => String(g.id) === chosenId)
    : undefined
  savingPersonalChannel.value = true
  try {
    const res = await api.setAccountPersonalChannel(targetId, {
      channel_id: matched ? matched.id : null,
      access_hash: matched?.access_hash ?? null,
    })
    if (isUnmounted) return
    toast(res.message || '主页展示频道已更新', 'success')
    if (props.account?.id === targetId) await loadPrivacy()
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新主页展示频道失败（需为该账号创建的公开频道）', 'error')
  } finally {
    if (!isUnmounted) savingPersonalChannel.value = false
  }
}

async function submitPrivacyUpdate() {
  if (!props.account || privacySaving.value) return
  const targetId = props.account.id
  privacySaving.value = true
  try {
    const ttlDays = Math.max(0, Math.min(365, Math.floor(Number(privacyForm.value.default_history_ttl_days) || 0)))
    const accTtlDays = Math.max(30, Math.min(730, Math.floor(Number(privacyForm.value.account_ttl_days) || 180)))
    const res = await api.updateAccountPrivacy(targetId, {
      phone_number: privacyForm.value.phone_number,
      chat_invite: privacyForm.value.chat_invite,
      last_seen: privacyForm.value.last_seen,
      forwards: privacyForm.value.forwards,
      profile_photo: privacyForm.value.profile_photo,
      archive_and_mute_new_noncontact_peers: privacyForm.value.archive_and_mute_new_noncontact_peers,
      hide_read_marks: privacyForm.value.hide_read_marks,
      new_noncontact_peers_require_premium: privacyForm.value.new_noncontact_peers_require_premium,
      default_history_ttl_days: ttlDays,
      account_ttl_days: accTtlDays,
      sensitive_enabled:
        privacySnap.value?.sensitive_can_change !== false
          ? privacyForm.value.sensitive_enabled
          : undefined,
      contact_signup_silent: privacyForm.value.contact_signup_silent,
      noncontact_peers_paid_stars: Math.max(
        0,
        Math.min(10000, Math.floor(Number(privacyForm.value.noncontact_peers_paid_stars) || 0)),
      ),
    })
    if (isUnmounted) return
    toast(res.message || '账号隐私设置已保存', 'success')
    if (props.account?.id === targetId) {
      await loadPrivacy()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存隐私设置失败', 'error')
  } finally {
    if (!isUnmounted) privacySaving.value = false
  }
}

/** 读取当前账号的 Telegram 原生通讯录联系人列表。 */
async function loadContacts() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++contactsSeq
  contactsLoading.value = true
  try {
    const res = await api.listAccountContacts(targetId)
    if (seq !== contactsSeq || props.account?.id !== targetId) return
    contactsList.value = res.contacts || []
  } catch (e: any) {
    if (!isUnmounted && seq === contactsSeq && props.account?.id === targetId) {
      toast(e?.message || '读取账号通讯录失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === contactsSeq) contactsLoading.value = false
  }
}

function exportContactsCsv() {
  const rowsSrc = filteredContacts.value
  if (rowsSrc.length === 0) return toast('当前没有可导出的通讯录联系人', 'info')
  const esc = (raw: unknown) => {
    let s = String(raw ?? '')
    const ts = s.trimStart()
    if (ts && ['=', '+', '-', '@', '\t', '\r'].includes(ts[0])) s = `'${s}`
    return `"${s.replace(/"/g, '""')}"`
  }
  const lines = [
    ['user_id', 'username', 'name', 'phone', 'is_mutual', 'is_premium', 'activity'].join(','),
    ...rowsSrc.map((c) =>
      [
        c.user_id,
        c.username ? `@${c.username}` : '',
        c.name,
        c.phone ? `+${c.phone}` : '',
        c.is_mutual ? 'yes' : 'no',
        c.is_premium ? 'yes' : 'no',
        c.last_seen_label,
      ]
        .map(esc)
        .join(','),
    ),
  ]
  const blob = new Blob(['\uFEFF' + lines.join('\r\n')], { type: 'text/csv;charset=utf-8' })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-contacts-${props.account?.phone || 'account'}-${rowsSrc.length}.csv`
  document.body.appendChild(a)
  a.click()
  document.body.removeChild(a)
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${rowsSrc.length} 条通讯录联系人 CSV`, 'success')
}

async function syncContactsToCrmPool() {
  if (!props.account || contactsSyncing.value) return
  const src = filteredContacts.value.filter((c) => !c.is_bot)
  if (src.length === 0) return toast('当前筛选下没有可同步的非机器人联系人', 'info')
  const rawSyncTag = contactsSyncTag.value.trim()
  const cleanSyncTag = rawSyncTag.replace(/^#+/, '').replace(/[\u0000-\u001F\u007F]/g, '').trim()
  if (rawSyncTag && !cleanSyncTag) {
    return toast('同步标签格式无效（请勿仅包含 # 或控制字符；留空将使用默认「通讯录」）', 'error')
  }
  contactsSyncing.value = true
  try {
    const label = `通讯录 · ${accountLabel(props.account)}`
    const payload: ScrapedLead[] = src.map((c) => ({
      user_id: c.user_id,
      access_hash: c.access_hash,
      username: c.username,
      name: c.name,
      phone: c.phone,
      is_admin: false,
      source: 'member',
      last_seen_label: c.last_seen_label,
      is_premium: c.is_premium,
      source_group: label,
    }))
    const res = await api.saveLeadPool(payload, cleanSyncTag || '通讯录')
    if (isUnmounted) return
    toast(`已将 ${res.saved} 位通讯录联系人同步至 CRM 线索池（总计 ${res.total} 条）`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '同步至 CRM 线索池失败', 'error')
  } finally {
    if (!isUnmounted) contactsSyncing.value = false
  }
}

async function submitAddContact() {
  if (!props.account || addingContact.value) return
  const phone = newContactPhone.value.trim()
  const name = newContactName.value.trim()
  if (!phone) return toast('请输入带国际区号的手机号（如 +8613800000000）', 'error')
  if (!name) return toast('请输入联系人备注姓名', 'error')
  const targetId = props.account.id
  addingContact.value = true
  try {
    const res = await api.addAccountContact(targetId, { phone, first_name: name })
    if (isUnmounted) return
    if (props.account?.id === targetId) {
      newContactPhone.value = ''
      newContactName.value = ''
    }
    if (res.matched && res.contact) {
      toast(`已添加联系人「${res.contact.name}」${res.contact.username ? ` (@${res.contact.username})` : ''}`, 'success')
      if (props.account?.id === targetId) await loadContacts()
    } else {
      toast('已提交导入，但该手机号未匹配到公开注册的 Telegram 用户', 'info')
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '添加通讯录联系人失败', 'error')
  } finally {
    if (!isUnmounted) addingContact.value = false
  }
}

async function removeContact(c: AccountContactItem) {
  if (!props.account || deletingContactId.value !== null) return
  const targetId = props.account.id
  deletingContactId.value = c.user_id
  try {
    const ok = await askConfirm({
      title: '删除通讯录联系人',
      message: `确定从当前账号的 Telegram 通讯录移除「${c.name}${c.username ? ` (@${c.username})` : ''}」？`,
      confirmText: '确认删除',
      danger: true,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    await api.deleteAccountContact(targetId, {
      user_id: c.user_id,
      access_hash: c.access_hash,
    })
    if (isUnmounted) return
    if (props.account?.id === targetId) {
      contactsList.value = contactsList.value.filter((x) => x.user_id !== c.user_id)
    }
    toast(`已从通讯录删除「${c.name}」`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '删除联系人失败', 'error')
  } finally {
    if (!isUnmounted && deletingContactId.value === c.user_id) deletingContactId.value = null
  }
}

/** 查询当前账号在 Telegram 服务器的原生黑名单列表。 */
async function loadBlockedPeers() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++blockedSeq
  blockedLoading.value = true
  try {
    const res = await api.listAccountBlocked(targetId, 80)
    if (seq !== blockedSeq || props.account?.id !== targetId) return
    blockedList.value = res.items || []
    blockedTotal.value = res.total || blockedList.value.length
  } catch (e: any) {
    if (!isUnmounted && seq === blockedSeq && props.account?.id === targetId) {
      toast(e?.message || '读取黑名单列表失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === blockedSeq) {
      blockedLoading.value = false
    }
  }
}

/** 解除当前账号对指定用户或频道的 Telegram 原生拉黑。 */
async function unblockPeer(item: BlockedPeerItem) {
  if (!props.account || unblockingPeerId.value !== null) return
  const targetId = props.account.id
  unblockingPeerId.value = item.peer_id
  try {
    const ok = await askConfirm({
      title: '解除 Telegram 原生拉黑',
      message: `确定将「${item.name}${item.username ? ` (@${item.username})` : ''}」移出当前账号的 Telegram 黑名单？`,
      confirmText: '确认解除拉黑',
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.unblockAccountPeer(targetId, {
      peer_id: item.peer_id,
      peer_kind: item.peer_kind,
      access_hash: item.access_hash,
    })
    if (isUnmounted) return
    if (props.account?.id === targetId) {
      blockedList.value = blockedList.value.filter((x) => x.peer_id !== item.peer_id)
      blockedTotal.value = Math.max(0, blockedTotal.value - 1)
    }
    toast(res.message || '已解除拉黑', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '解除拉黑失败', 'error')
  } finally {
    if (!isUnmounted && unblockingPeerId.value === item.peer_id) unblockingPeerId.value = null
  }
}

/** 批量安全解除当前筛选结果中的原生拉黑（单批上限 30 条，串行节流防触发 Telegram 频控）。 */
async function batchUnblockFiltered() {
  if (!props.account || batchUnblocking.value || unblockingPeerId.value !== null) return
  const targets = filteredBlockedList.value.slice(0, 30)
  if (targets.length === 0) return
  const targetId = props.account.id
  const cappedHint =
    filteredBlockedList.value.length > 30
      ? `（当前筛选共 ${filteredBlockedList.value.length} 条，为防频控本次先批量解除前 30 条）`
      : ''
  batchUnblocking.value = true
  try {
    const ok = await askConfirm({
      title: '批量解除 Telegram 原生拉黑',
      message: `确定依次将 ${targets.length} 位对象移出当前账号的 Telegram 黑名单？${cappedHint}`,
      confirmText: `批量解除 (${targets.length})`,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    let okCount = 0
    let failCount = 0
    const removedIds = new Set<number>()
    for (let i = 0; i < targets.length; i++) {
      if (isUnmounted || props.account?.id !== targetId) break
      const item = targets[i]
      batchUnblockProgress.value = `${i + 1}/${targets.length}`
      try {
        await api.unblockAccountPeer(targetId, {
          peer_id: item.peer_id,
          peer_kind: item.peer_kind,
          access_hash: item.access_hash,
        })
        okCount += 1
        removedIds.add(item.peer_id)
      } catch {
        failCount += 1
      }
      if (i + 1 < targets.length) {
        await new Promise((r) => setTimeout(r, 150))
      }
    }
    if (!isUnmounted && props.account?.id === targetId && removedIds.size > 0) {
      blockedList.value = blockedList.value.filter((x) => !removedIds.has(x.peer_id))
      blockedTotal.value = Math.max(0, blockedTotal.value - removedIds.size)
    }
    if (!isUnmounted) {
      toast(
        failCount > 0
          ? `批量解除完成：成功 ${okCount} 条，失败 ${failCount} 条`
          : `已成功批量解除 ${okCount} 条黑名单记录`,
        failCount > 0 ? 'info' : 'success',
      )
    }
  } finally {
    if (!isUnmounted) {
      batchUnblocking.value = false
      batchUnblockProgress.value = ''
    }
  }
}

/** 查询当前账号在 Telegram 服务器的全部活跃登录设备列表与第三方网站授权（含切号与连点竞态保护）。 */
async function loadDevices() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++devicesSeq
  devicesLoading.value = true
  try {
    const [res, webRes] = await Promise.all([
      api.listAccountDevices(targetId),
      api.listAccountWebSessions(targetId).catch(() => ({ web_sessions: [] })),
    ])
    if (seq !== devicesSeq || props.account?.id !== targetId) return
    devicesList.value = res.devices
    if (res.authorization_ttl_days && res.authorization_ttl_days >= 7) {
      const s = String(res.authorization_ttl_days)
      authTtlDays.value = ['7', '30', '90', '180', '365'].includes(s) ? s : '180'
    }
    webSessionsList.value = webRes.web_sessions || []
  } catch (e: any) {
    if (!isUnmounted && seq === devicesSeq && props.account?.id === targetId) {
      toast(e?.message || '读取登录设备失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === devicesSeq) {
      devicesLoading.value = false
    }
  }
}

async function saveAuthTtlDays() {
  if (!props.account || savingAuthTtl.value) return
  const targetId = props.account.id
  const days = Number(authTtlDays.value) || 30
  savingAuthTtl.value = true
  try {
    const res = await api.setAccountDeviceTtl(targetId, days)
    if (isUnmounted) return
    toast(res.message || `不活跃会话自动下线周期已设为 ${days} 天`, 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新不活跃会话下线周期失败', 'error')
  } finally {
    if (!isUnmounted) savingAuthTtl.value = false
  }
}

async function kickWebSession(hash?: string | null) {
  if (!props.account || kickingWebSession.value) return
  const targetId = props.account.id
  kickingWebSession.value = true
  try {
    const ok = await askConfirm({
      title: hash ? '断开该第三方网站授权' : '断开全部第三方网站授权',
      message: hash
        ? '确定撤销此账号在该网站的 Telegram Login 登录授权？'
        : '确定断开该账号在所有第三方网站的 Telegram Login Widget 登录会话？',
      confirmText: '确认断开',
      danger: true,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.kickAccountWebSessions(targetId, hash)
    if (isUnmounted) return
    toast(res.message || '已断开第三方网站授权', 'success')
    if (props.account?.id === targetId) {
      await loadDevices()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '断开网站授权失败', 'error')
  } finally {
    if (!isUnmounted) kickingWebSession.value = false
  }
}

/** 踢出单个设备或一键强制下线除当前会话外的全部其他设备。 */
async function kickDevice(hash?: string | null) {
  if (!props.account || kickingDevice.value) return
  const targetId = props.account.id
  kickingDevice.value = true
  try {
    const ok = await askConfirm({
      title: hash ? '踢出该登录设备' : '踢出全部其他设备',
      message: hash
        ? '确定强制下线该设备？此操作会立即撤销该设备的登录会话。'
        : '确定下线除当前会话之外的所有其他登录设备？',
      confirmText: '确认踢出',
      danger: true,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.kickAccountDevices(targetId, hash)
    if (isUnmounted) return
    toast(res.message, 'success')
    if (props.account?.id === targetId) {
      await loadDevices()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '踢出设备失败', 'error')
  } finally {
    if (!isUnmounted) kickingDevice.value = false
  }
}

/** 查询账号两步验证（2FA）开启状态与密码提示（含切号与连点竞态保护）。 */
async function loadTwoFa() {
  if (!props.account) return
  const targetId = props.account.id
  const seq = ++twoFaSeq
  twoFaLoading.value = true
  try {
    const res = await api.getAccountTwoFa(targetId)
    if (seq !== twoFaSeq || props.account?.id !== targetId) return
    twoFaStatus.value = res
    twoFaHint.value = res.hint || ''
  } catch (e: any) {
    if (!isUnmounted && seq === twoFaSeq && props.account?.id === targetId) {
      toast(e?.message || '读取 2FA 状态失败', 'error')
    }
  } finally {
    if (!isUnmounted && seq === twoFaSeq) {
      twoFaLoading.value = false
    }
  }
}

/** 设置、修改或清除账号两步验证云密码。 */
async function submitTwoFaUpdate(disable = false) {
  if (!props.account || twoFaBusy.value) return
  const targetId = props.account.id
  if (twoFaStatus.value?.has_password && !twoFaCurPass.value) {
    return toast('该账号已开启 2FA，请先输入当前两步验证密码', 'error')
  }
  if (!disable && twoFaNewPass.value.trim().length < 4) {
    return toast('新两步验证密码至少 4 位字符', 'error')
  }
  twoFaBusy.value = true
  try {
    const ok = await askConfirm({
      title: disable ? '关闭两步验证密码' : '更新两步验证密码',
      message: disable
        ? '确定清除该 Telegram 账号的两步验证云密码？'
        : '确定为该账号设置 / 修改两步验证云密码？请妥善记录新密码。',
      confirmText: disable ? '确认关闭' : '确认更新',
      danger: disable,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.updateAccountTwoFa(targetId, {
      current_password: twoFaCurPass.value,
      new_password: disable ? '' : twoFaNewPass.value,
      hint: disable ? '' : twoFaHint.value,
    })
    if (isUnmounted) return
    toast(res.message, 'success')
    if (props.account?.id === targetId) {
      twoFaCurPass.value = ''
      twoFaNewPass.value = ''
      await loadTwoFa()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '更新两步验证失败', 'error')
  } finally {
    if (!isUnmounted) twoFaBusy.value = false
  }
}

async function handleDeclineTwoFaReset() {
  if (!props.account || twoFaBusy.value) return
  const targetId = props.account.id
  twoFaBusy.value = true
  try {
    const ok = await askConfirm({
      title: '立即中止 7 天 2FA 密码重置',
      message:
        '确定调用 Telegram 官方 account.declinePasswordReset 立刻撤销正在进行的 7 天强制重置 2FA 倒计时？',
      confirmText: '立即中止重置',
      danger: true,
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.declineAccountTwoFaReset(targetId)
    if (isUnmounted) return
    toast(res.message || '已中止 2FA 强制重置', 'success')
    if (props.account?.id === targetId) {
      await loadTwoFa()
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '中止 2FA 重置失败', 'error')
  } finally {
    if (!isUnmounted) twoFaBusy.value = false
  }
}

async function handleClearAllDrafts() {
  if (!props.account || clearingDrafts.value) return
  const targetId = props.account.id
  const phone = props.account.phone
  clearingDrafts.value = true
  try {
    const ok = await askConfirm({
      title: '清空云端全部会话草稿',
      message: `确定清空账号 ${phone} 在 Telegram 云端所有私聊/群聊中残留的未发送草稿？`,
      confirmText: '清空草稿',
    })
    if (!ok || isUnmounted || !props.account || props.account.id !== targetId) return
    const res = await api.clearAccountDrafts(targetId)
    if (isUnmounted) return
    toast(res.message || '已清空云端全部草稿', 'success')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '清空云端草稿失败', 'error')
  } finally {
    if (!isUnmounted) clearingDrafts.value = false
  }
}

const isSecurityMutating = computed(
  () =>
    kickingDevice.value ||
    kickingWebSession.value ||
    savingAuthTtl.value ||
    twoFaBusy.value ||
    clearingDrafts.value ||
    privacySaving.value ||
    savingLiveProfile.value ||
    updatingAvatar.value ||
    savingPersonalChannel.value ||
    contactsSyncing.value ||
    addingContact.value ||
    deletingContactId.value !== null ||
    unblockingPeerId.value !== null ||
    batchUnblocking.value,
)

/** 支持按 Escape 快捷键关闭账号安全弹窗（当上层确认框打开时由确认框优先消费 Escape）。 */
useEscapeKey(
  () => Boolean(props.account) && !isSecurityMutating.value,
  () => emit('close'),
)
</script>

<template>
  <div
    v-if="account"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!isSecurityMutating && emit('close')"
  >
    <div class="modal-panel flex max-h-[88dvh] w-full max-w-3xl flex-col overflow-hidden">
      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div>
          <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
            账号安全与资产管理 · {{ accountLabel(account) }}
          </h3>
          <p class="mt-0.5 text-xs text-[var(--muted)]">管理当前 Telegram 账号的活跃设备、2FA 云密码、隐私规则、原生黑名单与通讯录联系人</p>
        </div>
        <button class="btn btn-xs" :disabled="isSecurityMutating" @click="emit('close')">关闭</button>
      </div>

      <div
        v-if="isCurrentAccountUnavailable"
        class="border-b border-amber-500/30 bg-amber-500/10 px-6 py-2.5 text-xs text-amber-800 dark:text-amber-300"
      >
        当前账号状态为「{{ account.status }}」，在线安全管理操作（设备 / 2FA / 隐私 / 黑名单 / 通讯录）需先在账号池完成登录检测恢复正常后方可执行。
      </div>

      <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-6 py-2.5">
        <div class="segmented flex-wrap">
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === 'devices' ? 'segmented-btn-active' : ''"
            :disabled="isSecurityMutating"
            @click="
              () => {
                activeTab = 'devices'
                loadDevices()
              }
            "
          >
            <Laptop class="mr-1 inline h-3.5 w-3.5" />
            设备
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === '2fa' ? 'segmented-btn-active' : ''"
            :disabled="isSecurityMutating"
            @click="
              () => {
                activeTab = '2fa'
                loadTwoFa()
              }
            "
          >
            <KeyRound class="mr-1 inline h-3.5 w-3.5" />
            2FA
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === 'privacy' ? 'segmented-btn-active' : ''"
            :disabled="isSecurityMutating"
            @click="
              () => {
                activeTab = 'privacy'
                loadPrivacy()
              }
            "
          >
            <ShieldCheck class="mr-1 inline h-3.5 w-3.5" />
            隐私设置
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === 'blocked' ? 'segmented-btn-active' : ''"
            :disabled="isSecurityMutating"
            @click="
              () => {
                activeTab = 'blocked'
                loadBlockedPeers()
              }
            "
          >
            <Ban class="mr-1 inline h-3.5 w-3.5" />
            黑名单{{ blockedTotal > 0 ? ` (${blockedTotal})` : '' }}
          </button>
          <button
            type="button"
            class="segmented-btn"
            :class="activeTab === 'contacts' ? 'segmented-btn-active' : ''"
            :disabled="isSecurityMutating"
            @click="
              () => {
                activeTab = 'contacts'
                loadContacts()
              }
            "
          >
            <BookUser class="mr-1 inline h-3.5 w-3.5" />
            通讯录{{ contactsList.length > 0 ? ` (${contactsList.length})` : '' }}
          </button>
        </div>
        <div v-if="activeTab === 'devices'" class="flex items-center gap-2">
          <button class="btn btn-xs" :disabled="devicesLoading || kickingDevice" @click="loadDevices">刷新列表</button>
          <button
            class="btn btn-danger btn-xs"
            :disabled="kickingDevice || devicesLoading || devicesList.length <= 1"
            @click="kickDevice(null)"
          >
            踢出全部其他设备
          </button>
        </div>
        <div v-else-if="activeTab === 'privacy'" class="flex items-center gap-2">
          <button class="btn btn-xs" :disabled="privacyLoading || privacySaving" @click="loadPrivacy">刷新</button>
        </div>
        <div v-else-if="activeTab === 'blocked'" class="flex items-center gap-2">
          <button class="btn btn-xs" :disabled="blockedLoading || unblockingPeerId !== null" @click="loadBlockedPeers">
            刷新黑名单
          </button>
        </div>
        <div v-else-if="activeTab === 'contacts'" class="flex items-center gap-2">
          <button class="btn btn-xs" :disabled="contactsLoading || contactsSyncing" @click="loadContacts">刷新</button>
        </div>
      </div>

      <div v-if="activeTab === 'devices'" class="flex-1 space-y-4 overflow-y-auto px-4 py-3">
        <!-- 不活跃设备会话自动下线周期（account.setAuthorizationTTL） -->
        <div class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs">
          <div>
            <div class="font-medium text-[var(--ink)]">不活跃设备会话自动下线周期（Authorization TTL）</div>
            <div class="text-[11px] text-[var(--muted)]">
              若旧设备超过以下天数未活跃将由 Telegram 自动强踢下线（防历史残留/号商隐蔽会话潜伏）
            </div>
          </div>
          <div class="flex items-center gap-1.5">
            <div class="w-40">
              <AppSelect v-model="authTtlDays" :options="AUTH_TTL_OPTIONS" size="sm" />
            </div>
            <button
              type="button"
              class="btn btn-primary btn-xs shrink-0"
              :disabled="savingAuthTtl || devicesLoading"
              @click="saveAuthTtlDays"
            >
              {{ savingAuthTtl ? '保存中…' : '应用周期' }}
            </button>
          </div>
        </div>

        <div class="table-wrap">
          <div v-if="devicesLoading" class="py-12 text-center text-xs text-[var(--muted)]">正在读取 Telegram 活跃会话…</div>
          <table v-else class="data-table">
          <thead>
            <tr>
              <th>设备 / 客户端</th>
              <th>IP 与地区</th>
              <th>最近活跃</th>
              <th class="w-24 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="devicesList.length === 0">
              <td colspan="4" class="py-10 text-center text-xs text-[var(--muted)]">未读取到设备列表</td>
            </tr>
            <tr v-for="d in devicesList" :key="d.hash">
              <td>
                <div class="flex items-center gap-1.5 font-medium text-[var(--ink)]">
                  <span>{{ d.device_model || '未知设备' }}</span>
                  <span v-if="d.current" class="badge badge-green">当前会话</span>
                </div>
                <div class="text-[11.5px] text-[var(--muted)]">
                  {{ d.app_name }} {{ d.app_version }} · {{ d.platform }} {{ d.system_version }}
                </div>
              </td>
              <td class="text-xs text-[var(--ink-secondary)]">
                <div class="mono">{{ d.ip }}</div>
                <div class="text-[11px] text-[var(--muted)]">{{ d.country }} {{ d.region }}</div>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">
                <div>{{ d.date_active }}</div>
                <div class="text-[11px] opacity-80">登录：{{ d.date_created }}</div>
              </td>
              <td class="text-right">
                <button
                  v-if="!d.current"
                  class="btn btn-danger btn-xs"
                  :disabled="kickingDevice"
                  @click="kickDevice(d.hash)"
                >
                  踢出
                </button>
                <span v-else class="text-[11px] text-[var(--muted)]">本机</span>
              </td>
            </tr>
          </tbody>
        </table>
        </div>

        <!-- 第三方网站 Telegram Login Widget 授权会话审计（account.getWebAuthorizations） -->
        <div class="space-y-2 rounded-[8px] border border-[var(--line-subtle)] p-3 text-xs">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <div class="flex items-center gap-1.5 font-semibold text-[var(--ink)]">
              <Globe class="h-3.5 w-3.5 text-sky-600" />
              <span>第三方网站 Telegram Login 授权会话（{{ webSessionsList.length }}）</span>
            </div>
            <button
              v-if="webSessionsList.length > 0"
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="kickingWebSession || devicesLoading"
              @click="kickWebSession(null)"
            >
              断开全部网站授权
            </button>
          </div>
          <div v-if="webSessionsList.length === 0" class="py-3 text-center text-[11.5px] text-[var(--muted)]">
            当前无第三方网站 Telegram Login 登录授权残留，安全状态良好
          </div>
          <table v-else class="data-table">
            <thead>
              <tr>
                <th>授权网站 / 关联 Bot</th>
                <th>浏览器与 IP</th>
                <th>最近活跃</th>
                <th class="w-20 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="w in webSessionsList" :key="w.hash">
                <td>
                  <div class="font-medium text-[var(--ink)]">{{ w.domain || '未知域名' }}</div>
                  <div class="text-[11px] text-[var(--muted)]">
                    {{ w.bot_name }}{{ w.bot_username ? ` (@${w.bot_username})` : '' }}
                  </div>
                </td>
                <td class="text-[11.5px] text-[var(--ink-secondary)]">
                  <div>{{ w.browser }} · {{ w.platform }}</div>
                  <div class="mono text-[10.5px] text-[var(--muted)]">{{ w.ip }} {{ w.region }}</div>
                </td>
                <td class="tabular-nums text-[11px] text-[var(--muted)]">{{ w.date_active }}</td>
                <td class="text-right">
                  <button
                    type="button"
                    class="btn btn-danger btn-xs"
                    :disabled="kickingWebSession"
                    @click="kickWebSession(w.hash)"
                  >
                    断开
                  </button>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div v-else-if="activeTab === 'privacy'" class="space-y-4 overflow-y-auto p-6">
        <div v-if="privacyLoading" class="py-8 text-center text-xs text-[var(--muted)]">正在读取 Telegram 实时资料与隐私规则…</div>
        <template v-else-if="privacySnap">
          <div
            v-if="liveProfile"
            class="space-y-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs"
          >
            <div class="flex flex-wrap items-center justify-between gap-2">
              <div class="flex flex-wrap items-center gap-1.5">
                <span class="font-semibold text-[var(--ink)]">
                  {{ [liveProfile.first_name, liveProfile.last_name].filter(Boolean).join(' ') || `ID ${liveProfile.user_id}` }}
                </span>
                <span v-if="liveProfile.username" class="mono text-[var(--accent)]">@{{ liveProfile.username }}</span>
                <span v-if="liveProfile.is_premium" class="badge badge-blue !py-0 !text-[10px]">Premium</span>
                <span v-if="liveProfile.is_verified" class="badge badge-green !py-0 !text-[10px]">官方认证</span>
                <span v-if="liveProfile.is_scam" class="badge badge-red !py-0 !text-[10px]">SCAM 风控标记</span>
                <span v-if="liveProfile.is_fake" class="badge badge-red !py-0 !text-[10px]">FAKE 风控标记</span>
                <span v-if="liveProfile.ttl_period_days" class="badge badge-gray !py-0 !text-[10px] tabular-nums">
                  默认自毁 {{ liveProfile.ttl_period_days }} 天
                </span>
                <span v-if="liveProfile.birthday" class="badge badge-gray !py-0 !text-[10px] tabular-nums">
                  🎂 {{ liveProfile.birthday.year ? `${liveProfile.birthday.year}-` : '' }}{{ String(liveProfile.birthday.month).padStart(2, '0') }}-{{ String(liveProfile.birthday.day).padStart(2, '0') }}
                </span>
                <span
                  v-if="liveProfile.stars_balance !== undefined && liveProfile.stars_balance !== null"
                  class="badge badge-amber !py-0 !text-[10px] tabular-nums"
                  title="Telegram Stars 账户余额（payments.getStarsStatus）"
                >
                  ⭐ {{ liveProfile.stars_balance.toLocaleString() }} Stars<template v-if="(liveProfile.stars_active_subscriptions || 0) > 0"> · {{ liveProfile.stars_active_subscriptions }} 订阅</template>
                </span>
                <span
                  v-if="liveProfile.personal_channel_id"
                  class="badge badge-green !py-0 !text-[10px]"
                  :title="`主页资料卡已绑定频道 ID ${liveProfile.personal_channel_id}`"
                >
                  <Megaphone class="mr-0.5 inline h-2.5 w-2.5" />
                  主页频道：{{ liveProfile.personal_channel_title || `#${liveProfile.personal_channel_id}` }}
                  <template v-if="liveProfile.personal_channel_username">
                    (@{{ liveProfile.personal_channel_username }})
                  </template>
                </span>
              </div>
              <button
                type="button"
                class="btn btn-xs"
                @click="
                  () => {
                    showEditProfile = !showEditProfile
                    if (showEditProfile && liveProfile) {
                      editProfFirst = liveProfile.first_name || ''
                      editProfLast = liveProfile.last_name || ''
                      editProfUsername = liveProfile.username || ''
                      editProfAbout = liveProfile.about || ''
                      editProfBdayYear = liveProfile.birthday?.year ? String(liveProfile.birthday.year) : ''
                      editProfBdayMonth = liveProfile.birthday ? String(liveProfile.birthday.month) : ''
                      editProfBdayDay = liveProfile.birthday ? String(liveProfile.birthday.day) : ''
                    }
                  }
                "
              >
                {{ showEditProfile ? '收起编辑' : '快速编辑资料' }}
              </button>
            </div>
            <p v-if="!showEditProfile && liveProfile.about" class="whitespace-pre-wrap break-words text-[11.5px] text-[var(--ink-secondary)]">
              简介：{{ liveProfile.about }}
            </p>
            <p v-else-if="!showEditProfile" class="text-[11px] text-[var(--muted)]">当前账号尚未设置个人简介（Bio）</p>
            <!-- 内联单号资料即时修改表单 -->
            <div v-if="showEditProfile" class="space-y-2 border-t border-[var(--line-subtle)] pt-2">
              <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
                <input v-model="editProfFirst" maxlength="64" class="input !bg-[var(--surface)] !py-1 text-xs" placeholder="名字 First Name" />
                <input v-model="editProfLast" maxlength="64" class="input !bg-[var(--surface)] !py-1 text-xs" placeholder="姓氏 Last Name（选填）" />
                <input v-model="editProfUsername" maxlength="33" class="input mono !bg-[var(--surface)] !py-1 text-xs" placeholder="@username（留空清除）" />
              </div>
              <div class="flex items-center gap-2">
                <input
                  v-model="editProfAbout"
                  :maxlength="liveProfile.is_premium ? 140 : 70"
                  class="input flex-1 !bg-[var(--surface)] !py-1 text-xs"
                  :placeholder="`个人简介 Bio（上限 ${liveProfile.is_premium ? 140 : 70} 字）`"
                />
                <span
                  class="shrink-0 tabular-nums text-[10.5px]"
                  :class="
                    editProfAbout.trim().length > (liveProfile.is_premium ? 140 : 70)
                      ? 'font-semibold text-rose-600 dark:text-rose-400'
                      : 'text-[var(--muted)]'
                  "
                >
                  {{ editProfAbout.trim().length }}/{{ liveProfile.is_premium ? 140 : 70 }}
                </span>
                <button
                  type="button"
                  class="btn btn-primary btn-xs shrink-0"
                  :disabled="savingLiveProfile"
                  @click="submitLiveProfileEdit(false)"
                >
                  {{ savingLiveProfile ? '保存中…' : '保存资料' }}
                </button>
              </div>
              <div class="flex flex-wrap items-center gap-2 text-[11px]">
                <span class="text-[var(--muted)]">公开生日 (updateBirthday)：</span>
                <input
                  v-model="editProfBdayYear"
                  maxlength="4"
                  class="input mono !w-20 !bg-[var(--surface)] !py-0.5 text-center text-xs"
                  placeholder="年份选填"
                />
                <input
                  v-model="editProfBdayMonth"
                  maxlength="2"
                  class="input mono !w-14 !bg-[var(--surface)] !py-0.5 text-center text-xs"
                  placeholder="月"
                />
                <input
                  v-model="editProfBdayDay"
                  maxlength="2"
                  class="input mono !w-14 !bg-[var(--surface)] !py-0.5 text-center text-xs"
                  placeholder="日"
                />
                <button
                  v-if="liveProfile.birthday"
                  type="button"
                  class="btn btn-xs text-rose-600 dark:text-rose-400"
                  :disabled="savingLiveProfile"
                  @click="submitLiveProfileEdit(true)"
                >
                  清除生日
                </button>
              </div>
              <!-- 单号即时头像上传/清除 + 主页展示频道绑定 -->
              <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-2">
                <div class="flex flex-wrap items-center gap-2">
                  <input
                    ref="avatarFileInput"
                    type="file"
                    accept="image/png,image/jpeg,image/webp,image/gif"
                    class="hidden"
                    @change="onSelectLiveAvatar"
                  />
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="updatingAvatar"
                    @click="avatarFileInput?.click()"
                  >
                    <Camera class="h-3 w-3" />
                    {{ updatingAvatar ? '处理中…' : '更换头像' }}
                  </button>
                  <label class="inline-flex cursor-pointer items-center gap-1 text-[11px] text-[var(--muted)]">
                    <input v-model="avatarClearOld" type="checkbox" class="rounded" />
                    同时清理旧头像
                  </label>
                  <button
                    type="button"
                    class="btn btn-xs text-rose-600 hover:bg-rose-50 dark:text-rose-400 dark:hover:bg-rose-500/10"
                    :disabled="updatingAvatar"
                    @click="clearAccountAvatars"
                  >
                    清空头像
                  </button>
                </div>
                <div class="flex flex-wrap items-center gap-1.5">
                  <div class="w-48">
                    <AppSelect
                      v-model="personalChannelChoice"
                      :options="accountChannelOptions"
                      size="sm"
                    />
                  </div>
                  <button
                    type="button"
                    class="btn btn-xs"
                    :disabled="savingPersonalChannel"
                    title="将该账号拥有的公开频道挂载到个人主页资料卡"
                    @click="savePersonalChannel(false)"
                  >
                    {{ savingPersonalChannel ? '保存中…' : '保存主页频道' }}
                  </button>
                  <button
                    v-if="liveProfile.personal_channel_id"
                    type="button"
                    class="btn btn-xs text-rose-600 dark:text-rose-400"
                    :disabled="savingPersonalChannel"
                    @click="savePersonalChannel(true)"
                  >
                    解绑
                  </button>
                </div>
              </div>
            </div>
          </div>
          <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">谁可以看到我的手机号</label>
              <AppSelect v-model="privacyForm.phone_number" :options="PRIVACY_LEVEL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">谁可以拉我进群/频道</label>
              <AppSelect v-model="privacyForm.chat_invite" :options="PRIVACY_LEVEL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">谁可以看到我的上线时间</label>
              <AppSelect v-model="privacyForm.last_seen" :options="PRIVACY_LEVEL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">转发我的消息时附带主页链接</label>
              <AppSelect v-model="privacyForm.forwards" :options="PRIVACY_LEVEL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">谁可以看到我的头像</label>
              <AppSelect v-model="privacyForm.profile_photo" :options="PRIVACY_LEVEL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">新对话默认消息定时自毁（Auto-Delete）</label>
              <AppSelect v-model="privacyForm.default_history_ttl_days" :options="DEFAULT_TTL_OPTIONS" size="sm" />
            </div>
            <div>
              <label class="mb-1 flex items-center gap-1.5 text-xs font-medium text-[var(--ink-secondary)]">
                <span>离线自动注销防销毁周期（Account TTL）</span>
                <span
                  v-if="Number(privacyForm.account_ttl_days) <= 90"
                  class="badge badge-amber !py-0 !text-[10px]"
                >
                  周期偏短
                </span>
              </label>
              <AppSelect v-model="privacyForm.account_ttl_days" :options="ACCOUNT_TTL_OPTIONS" size="sm" />
            </div>
          </div>
          <div class="grid grid-cols-1 gap-2 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] px-3.5 py-2.5 text-xs sm:grid-cols-2">
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="privacyForm.archive_and_mute_new_noncontact_peers" type="checkbox" class="rounded" />
              <span>自动归档并静音陌生人新私聊</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="privacyForm.hide_read_marks" type="checkbox" class="rounded" />
              <span>隐藏私聊已读时间</span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)]">
              <input v-model="privacyForm.new_noncontact_peers_require_premium" type="checkbox" class="rounded" />
              <span>仅联系人/Premium 可发起私聊</span>
            </label>
            <label
              class="inline-flex items-center gap-2 text-[var(--ink-secondary)]"
              :class="privacySnap?.sensitive_can_change === false ? 'cursor-not-allowed opacity-60' : 'cursor-pointer'"
            >
              <input
                v-model="privacyForm.sensitive_enabled"
                type="checkbox"
                class="rounded"
                :disabled="privacySnap?.sensitive_can_change === false"
              />
              <span>
                解锁敏感频道/媒体过滤（Disable Filtering）
                <template v-if="privacySnap?.sensitive_can_change === false">（地区锁定）</template>
              </span>
            </label>
            <label class="inline-flex cursor-pointer items-center gap-2 text-[var(--ink-secondary)] sm:col-span-2">
              <input v-model="privacyForm.contact_signup_silent" type="checkbox" class="rounded" />
              <span>屏蔽「通讯录好友加入 Telegram」建聊通知（静默防刷屏）</span>
            </label>
            <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-2 sm:col-span-2">
              <span class="text-[var(--ink-secondary)]">
                陌生人私聊收费门槛（Telegram Stars，0 = 免费，1–10000 仅 Premium）
              </span>
              <input
                v-model.number="privacyForm.noncontact_peers_paid_stars"
                type="number"
                min="0"
                max="10000"
                class="input !w-24 !bg-[var(--surface)] !py-0.5 text-center tabular-nums text-xs"
              />
            </div>
          </div>
          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-[var(--line-subtle)] pt-3">
            <div class="flex flex-wrap items-center gap-1.5">
              <button type="button" class="btn btn-xs" :disabled="privacySaving" @click="applyMaxPrivacyPreset">
                防骚扰高隐私
              </button>
              <button type="button" class="btn btn-xs" :disabled="privacySaving" @click="applyBroadcastStealthPreset">
                群发/搬运隐身
              </button>
              <button type="button" class="btn btn-xs" :disabled="privacySaving" @click="applySupportDeskPreset">
                客服接单开放
              </button>
            </div>
            <button
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="privacySaving"
              @click="submitPrivacyUpdate"
            >
              {{ privacySaving ? '保存中…' : '保存隐私设置到 Telegram' }}
            </button>
          </div>
        </template>
        <div v-else class="flex flex-col items-center gap-2 py-10 text-center text-xs text-[var(--muted)]">
          <span>未能读取账号隐私设置，请重试。</span>
          <button type="button" class="btn btn-xs" @click="loadPrivacy">重新读取</button>
        </div>
      </div>

      <div v-else-if="activeTab === 'contacts'" class="flex flex-1 flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-2.5">
          <div class="relative min-w-[180px] flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="contactsSearch"
              class="input !py-1 !pl-8 !text-xs"
              placeholder="搜索姓名 / @用户名 / 手机号…"
            />
          </div>
          <div class="flex flex-wrap items-center gap-1.5">
            <input
              v-model="contactsSyncTag"
              maxlength="24"
              class="input !w-24 !py-1 !text-xs"
              placeholder="CRM 标签"
              title="导入 CRM 线索池时附带的标签"
            />
            <button
              type="button"
              class="btn btn-primary btn-xs"
              :disabled="contactsSyncing || filteredContacts.length === 0"
              @click="syncContactsToCrmPool"
            >
              <Database class="h-3 w-3" />
              {{ contactsSyncing ? '同步中…' : `入 CRM 线索池 (${filteredContacts.filter((c) => !c.is_bot).length})` }}
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="filteredContacts.length === 0"
              @click="exportContactsCsv"
            >
              <Download class="h-3 w-3" />
              导出 CSV
            </button>
          </div>
        </div>
        <!-- 按国际手机号快捷添加联系人 -->
        <div class="flex flex-wrap items-center gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-2 text-xs">
          <input
            v-model="newContactPhone"
            class="input mono !w-44 !bg-[var(--surface)] !py-1 !text-xs"
            placeholder="手机号（如 +14155550100）"
          />
          <input
            v-model="newContactName"
            maxlength="64"
            class="input !w-36 !bg-[var(--surface)] !py-1 !text-xs"
            placeholder="联系人姓名"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitAddContact() } }"
          />
          <button
            type="button"
            class="btn btn-xs"
            :disabled="addingContact || !newContactPhone.trim() || !newContactName.trim()"
            @click="submitAddContact"
          >
            <UserPlus class="h-3 w-3" />
            {{ addingContact ? '添加中…' : '添加联系人' }}
          </button>
        </div>
        <div class="table-wrap flex-1 overflow-y-auto px-2 py-2">
          <div v-if="contactsLoading" class="py-12 text-center text-xs text-[var(--muted)]">正在读取 Telegram 原生通讯录…</div>
          <table v-else class="data-table">
            <thead>
              <tr>
                <th>联系人</th>
                <th>@用户名 / ID</th>
                <th>手机号</th>
                <th>状态</th>
                <th class="w-16 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-if="filteredContacts.length === 0">
                <td colspan="5" class="py-10 text-center text-xs text-[var(--muted)]">
                  {{ contactsList.length === 0 ? '该账号通讯录暂无联系人' : '无匹配联系人' }}
                </td>
              </tr>
              <tr v-for="c in filteredContacts" :key="c.user_id">
                <td>
                  <div class="flex flex-wrap items-center gap-1.5 font-medium text-[var(--ink)]">
                    <span>{{ c.name }}</span>
                    <span v-if="c.is_mutual" class="badge badge-green !py-0 !text-[10px]">双向好友</span>
                    <span v-if="c.is_premium" class="badge badge-blue !py-0 !text-[10px]">Premium</span>
                    <span v-if="c.is_bot" class="badge badge-gray !py-0 !text-[10px]">Bot</span>
                  </div>
                </td>
                <td class="mono text-xs">
                  <div v-if="c.username" class="text-[var(--accent)]">@{{ c.username }}</div>
                  <div class="text-[11px] text-[var(--muted)]">ID {{ c.user_id }}</div>
                </td>
                <td class="mono text-xs text-[var(--ink-secondary)]">
                  {{ c.phone ? `+${c.phone}` : '—' }}
                </td>
                <td>
                  <span class="badge badge-gray text-[11px]">{{ c.last_seen_label }}</span>
                </td>
                <td class="text-right">
                  <button
                    type="button"
                    class="btn btn-ghost btn-xs text-rose-600 dark:text-rose-400"
                    :disabled="deletingContactId !== null"
                    title="从 Telegram 通讯录删除此联系人"
                    @click="removeContact(c)"
                  >
                    <Trash2 class="h-3 w-3" />
                  </button>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>

      <div v-else-if="activeTab === 'blocked'" class="flex flex-1 flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-2.5">
          <div class="relative min-w-[180px] flex-1">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="blockedSearch"
              class="input !py-1 !pl-8 !text-xs"
              placeholder="搜索黑名单姓名 / @用户名 / ID / 手机号…"
            />
          </div>
          <div class="flex items-center gap-2">
            <span class="text-[11px] text-[var(--muted)] tabular-nums">
              显示 {{ filteredBlockedList.length }} / {{ blockedTotal }}
            </span>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="blockedLoading || batchUnblocking || unblockingPeerId !== null || filteredBlockedList.length === 0"
              title="按当前筛选列表批量安全解除拉黑（单批最多 30 人，自动节流）"
              @click="batchUnblockFiltered"
            >
              {{
                batchUnblocking
                  ? `批量解除中 ${batchUnblockProgress}…`
                  : `批量解除${filteredBlockedList.length > 30 ? '前 30' : ` (${filteredBlockedList.length})`}`
              }}
            </button>
          </div>
        </div>
        <div class="table-wrap flex-1 overflow-y-auto px-2 py-2">
        <div v-if="blockedLoading" class="py-12 text-center text-xs text-[var(--muted)]">正在读取 Telegram 原生黑名单…</div>
        <table v-else class="data-table">
          <thead>
            <tr>
              <th>目标用户 / 频道</th>
              <th>用户名 / ID</th>
              <th>拉黑时间</th>
              <th class="w-28 text-right">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-if="filteredBlockedList.length === 0">
              <td colspan="4" class="py-10 text-center text-xs text-[var(--muted)]">
                {{ blockedList.length === 0 ? '该账号当前 Telegram 原生黑名单为空' : '当前搜索条件下无匹配黑名单记录' }}
              </td>
            </tr>
            <tr v-for="b in filteredBlockedList" :key="b.peer_id">
              <td>
                <div class="flex items-center gap-1.5 font-medium text-[var(--ink)]">
                  <span>{{ b.name }}</span>
                  <span v-if="b.is_bot" class="badge badge-gray !py-0 !text-[10px]">Bot</span>
                  <span v-else-if="b.peer_kind === 'channel'" class="badge badge-blue !py-0 !text-[10px]">频道</span>
                </div>
                <div v-if="b.phone" class="mono text-[11px] text-[var(--muted)]">+{{ b.phone }}</div>
              </td>
              <td class="mono text-xs text-[var(--ink-secondary)]">
                <div v-if="b.username" class="text-[var(--accent)]">@{{ b.username }}</div>
                <div class="text-[11px] text-[var(--muted)]">ID {{ b.peer_id }}</div>
              </td>
              <td class="tabular-nums text-xs text-[var(--muted)]">{{ b.blocked_at || '—' }}</td>
              <td class="text-right">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="unblockingPeerId !== null || batchUnblocking"
                  @click="unblockPeer(b)"
                >
                  {{ unblockingPeerId === b.peer_id ? '处理中…' : '解除拉黑' }}
                </button>
              </td>
            </tr>
          </tbody>
        </table>
        </div>
      </div>

      <div v-else class="space-y-4 overflow-y-auto p-6">
        <div v-if="twoFaLoading" class="py-8 text-center text-xs text-[var(--muted)]">正在查询两步验证状态…</div>
        <template v-else-if="twoFaStatus">
          <div
            v-if="twoFaStatus.pending_reset_date && twoFaStatus.pending_reset_date > 0"
            class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-rose-300 bg-rose-50 px-3.5 py-2.5 text-xs text-rose-800 dark:border-rose-500/40 dark:bg-rose-500/15 dark:text-rose-200"
          >
            <div>
              <div class="font-semibold">高危防回收预警：检测到正在进行的 7 天 2FA 强制重置倒计时！</div>
              <div class="mt-0.5 text-[11px] opacity-90">
                预计生效时间：{{ twoFaStatus.pending_reset_at || twoFaStatus.pending_reset_date }}（如非本人操作，请立即中止并踢除其他设备）
              </div>
            </div>
            <button
              type="button"
              class="btn btn-danger btn-xs shrink-0"
              :disabled="twoFaBusy"
              @click="handleDeclineTwoFaReset"
            >
              立即中止恶意重置
            </button>
          </div>

          <div class="surface-muted flex flex-wrap items-center justify-between gap-2 p-3.5 text-xs">
            <div class="flex flex-wrap items-center gap-2">
              <span class="font-semibold text-[var(--ink)]">当前状态：</span>
              <span class="badge" :class="twoFaStatus.has_password ? 'badge-green' : 'badge-amber'">
                {{ twoFaStatus.has_password ? '已开启两步验证' : '未设置两步验证' }}
              </span>
              <span v-if="twoFaStatus.has_recovery" class="badge badge-blue">已绑找回邮箱</span>
              <span
                v-if="twoFaStatus.login_email_pattern"
                class="badge badge-amber"
                title="请核实该登录验证码邮箱是否属于己方，避免原号商凭邮箱验证码偷登"
              >
                登录邮箱：{{ twoFaStatus.login_email_pattern }}
              </span>
              <span v-if="twoFaStatus.email_unconfirmed_pattern" class="badge badge-gray">
                待确认邮箱：{{ twoFaStatus.email_unconfirmed_pattern }}
              </span>
              <span v-if="twoFaStatus.hint" class="text-[var(--muted)]">密码提示：{{ twoFaStatus.hint }}</span>
            </div>
            <div class="flex items-center gap-1.5">
              <button
                type="button"
                class="btn btn-xs"
                :disabled="clearingDrafts"
                title="通过 messages.clearAllDrafts 一键清理该号云端全部残留草稿"
                @click="handleClearAllDrafts"
              >
                {{ clearingDrafts ? '清理中…' : '清空云端草稿' }}
              </button>
              <button class="btn btn-xs" :disabled="twoFaLoading || twoFaBusy" @click="loadTwoFa">刷新状态</button>
            </div>
          </div>

          <form class="grid grid-cols-1 gap-3 sm:grid-cols-2" @submit.prevent="submitTwoFaUpdate(false)">
            <div v-if="twoFaStatus.has_password" class="sm:col-span-2">
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">当前两步验证密码（必填）</label>
              <input v-model="twoFaCurPass" type="password" autocomplete="current-password" class="input" placeholder="输入原 2FA 密码" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">新两步验证密码</label>
              <input v-model="twoFaNewPass" type="password" autocomplete="new-password" class="input" placeholder="输入新密码（至少 4 位）" />
            </div>
            <div>
              <label class="mb-1 block text-xs font-medium text-[var(--ink-secondary)]">密码提示（可选）</label>
              <input
                v-model="twoFaHint"
                class="input"
                placeholder="方便记忆的提示词"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitTwoFaUpdate(false) } }"
              />
            </div>
          </form>

          <div class="flex flex-wrap items-center justify-between gap-2 pt-2">
            <button
              v-if="twoFaStatus.has_password"
              class="btn btn-danger btn-sm"
              :disabled="twoFaBusy"
              @click="submitTwoFaUpdate(true)"
            >
              清除 / 关闭 2FA
            </button>
            <span v-else class="text-xs text-[var(--muted)]">设置 2FA 可有效防止账号被其他设备盗用</span>
            <button class="btn btn-primary btn-sm" :disabled="twoFaBusy" @click="submitTwoFaUpdate(false)">
              {{ twoFaBusy ? '提交中…' : twoFaStatus.has_password ? '修改 2FA 密码' : '开启并设置 2FA' }}
            </button>
          </div>
        </template>
        <div v-else class="flex flex-col items-center gap-2.5 py-10 text-center text-xs text-[var(--muted)]">
          <span>未能读取到该账号的两步验证状态，请检查网络或代理连通性后重试。</span>
          <button type="button" class="btn btn-xs" :disabled="twoFaLoading || twoFaBusy" @click="loadTwoFa">重新读取 2FA 状态</button>
        </div>
      </div>
    </div>
  </div>
</template>
