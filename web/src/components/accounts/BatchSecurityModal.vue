<script setup lang="ts">
/**
 * 批量账号安全加固弹窗（一键应用隐私保护、踢出其他旧设备与统一设置 2FA 云密码）。
 *
 * 2FA 密码仅提交至后端短期进程内存令牌，绝不写入数据库、任务配置或操作日志。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { KeyRound, Laptop, ShieldCheck, ShieldOff } from 'lucide-vue-next'
import { api } from '../../api/client'
import { useEscapeKey } from '../../composables/useEscapeKey'
import { askConfirm, store, toast } from '../../stores/app'
import AppSelect from '../AppSelect.vue'

const props = defineProps<{
  open: boolean
  accountIds: string[]
}>()

const emit = defineEmits<{
  (e: 'close'): void
}>()

const hidePhone = ref(true)
const restrictGroupInvite = ref(true)
const hideLastSeen = ref(false)
const hideForwards = ref(true)
const archiveStrangerDms = ref(false)
const hideReadMarks = ref(false)
const defaultTtlChoice = ref<string>('keep')
const accountTtlChoice = ref<string>('keep')
const enableSensitiveContent = ref(false)
const disableContactSignupNotify = ref(false)
const kickOtherDevices = ref(false)

const BATCH_TTL_OPTIONS = [
  { value: 'keep', label: '保持原样（不修改）' },
  { value: '0', label: '关闭默认自毁' },
  { value: '1', label: '1 天（24 小时）' },
  { value: '7', label: '7 天（1 周）' },
  { value: '30', label: '30 天（1 个月）' },
  { value: '90', label: '90 天（3 个月）' },
]

const BATCH_ACCOUNT_TTL_OPTIONS = [
  { value: 'keep', label: '保持原样（不修改）' },
  { value: '180', label: '6 个月（180 天）' },
  { value: '365', label: '12 个月（365 天 · 推荐）' },
  { value: '548', label: '18 个月（548 天 · 防休眠销号）' },
  { value: '730', label: '24 个月（730 天 · 最长保号）' },
]
const setTwofa = ref(false)
const currentTwofaPass = ref('')
const newTwofaPass = ref('')
const twofaHint = ref('')
const interval = ref(3)
const concurrency = ref(2)
const submitting = ref(false)
const activePreset = ref<'' | 'new_import' | 'broadcast_stealth' | 'support_desk'>('')

function applySecurityPreset(preset: 'new_import' | 'broadcast_stealth' | 'support_desk') {
  activePreset.value = preset
  if (preset === 'new_import') {
    hidePhone.value = true
    restrictGroupInvite.value = true
    hideLastSeen.value = true
    hideForwards.value = true
    archiveStrangerDms.value = false
    hideReadMarks.value = false
    defaultTtlChoice.value = 'keep'
    accountTtlChoice.value = '548'
    enableSensitiveContent.value = false
    disableContactSignupNotify.value = true
    kickOtherDevices.value = true
    toast('已套用「新号入库防封」预设（含隐藏隐私、18个月防休眠销号与踢出原设备）', 'info')
  } else if (preset === 'broadcast_stealth') {
    hidePhone.value = true
    restrictGroupInvite.value = true
    hideLastSeen.value = true
    hideForwards.value = true
    archiveStrangerDms.value = true
    hideReadMarks.value = true
    defaultTtlChoice.value = 'keep'
    accountTtlChoice.value = '548'
    enableSensitiveContent.value = true
    disableContactSignupNotify.value = true
    kickOtherDevices.value = false
    toast('已套用「群发/搬运隐身」预设（陌生人私聊自动归档静音 + 解锁敏感频道）', 'info')
  } else {
    hidePhone.value = true
    restrictGroupInvite.value = true
    hideLastSeen.value = false
    hideForwards.value = true
    archiveStrangerDms.value = false
    hideReadMarks.value = false
    defaultTtlChoice.value = 'keep'
    accountTtlChoice.value = '730'
    enableSensitiveContent.value = false
    disableContactSignupNotify.value = true
    kickOtherDevices.value = false
    toast('已套用「客服承接标准」预设（保护客户私信不归档 + 24个月最长保号）', 'info')
  }
}

const armedPoliciesCount = computed(() => {
  let n = 0
  if (hidePhone.value) n++
  if (restrictGroupInvite.value) n++
  if (hideLastSeen.value) n++
  if (hideForwards.value) n++
  if (archiveStrangerDms.value) n++
  if (hideReadMarks.value) n++
  if (defaultTtlChoice.value !== 'keep') n++
  if (accountTtlChoice.value !== 'keep') n++
  if (enableSensitiveContent.value) n++
  if (disableContactSignupNotify.value) n++
  if (kickOtherDevices.value) n++
  if (setTwofa.value) n++
  return n
})
let isUnmounted = false
onBeforeUnmount(() => {
  isUnmounted = true
})

watch(
  () => props.open,
  (val) => {
    if (!val) {
      currentTwofaPass.value = ''
      newTwofaPass.value = ''
    }
  },
)

async function submitHarden() {
  if (submitting.value) return
  if (props.accountIds.length === 0) {
    return toast('请先勾选至少一个账号', 'error')
  }
  const ttlDays = defaultTtlChoice.value === 'keep' ? null : Number(defaultTtlChoice.value)
  const accTtlDays = accountTtlChoice.value === 'keep' ? null : Number(accountTtlChoice.value)
  if (
    !hidePhone.value &&
    !restrictGroupInvite.value &&
    !hideLastSeen.value &&
    !hideForwards.value &&
    !archiveStrangerDms.value &&
    !hideReadMarks.value &&
    ttlDays === null &&
    accTtlDays === null &&
    !enableSensitiveContent.value &&
    !disableContactSignupNotify.value &&
    !kickOtherDevices.value &&
    !setTwofa.value
  ) {
    return toast('请至少勾选一项安全加固策略', 'error')
  }
  if (setTwofa.value && newTwofaPass.value.trim().length < 4) {
    return toast('批量设置的新 2FA 云密码至少需要 4 位字符', 'error')
  }

  const actions: string[] = []
  if (hidePhone.value) actions.push('隐藏手机号')
  if (restrictGroupInvite.value) actions.push('禁止陌生人拉群')
  if (hideLastSeen.value) actions.push('隐藏上线时间')
  if (hideForwards.value) actions.push('隐藏转发消息来源链接')
  if (archiveStrangerDms.value) actions.push('陌生人新私聊自动归档静音')
  if (hideReadMarks.value) actions.push('隐藏私聊已读时间')
  if (ttlDays !== null) {
    actions.push(ttlDays === 0 ? '关闭默认消息自毁' : `新对话默认 ${ttlDays} 天消息自毁`)
  }
  if (accTtlDays !== null) {
    actions.push(`离线防自毁周期延长至 ${accTtlDays} 天`)
  }
  if (enableSensitiveContent.value) {
    actions.push('解锁敏感频道/媒体过滤')
  }
  if (disableContactSignupNotify.value) {
    actions.push('屏蔽通讯录好友加入建聊通知')
  }
  if (kickOtherDevices.value) actions.push('踢出其他所有设备')
  if (setTwofa.value) actions.push('统一更新 2FA 云密码')

  const snapshotIds = [...props.accountIds]
  submitting.value = true
  try {
    const ok = await askConfirm({
      title: `确认批量安全加固（${snapshotIds.length} 个账号）`,
      message: `即将对所选 ${snapshotIds.length} 个账号执行：${actions.join('、')}。\n${kickOtherDevices.value ? '注意：踢出其他设备会立即下线该号在其他终端的登录态。\n' : ''}${setTwofa.value ? '请务必妥善记下您输入的新 2FA 云密码，系统出于安全考虑不会在数据库中保存明文密码。' : ''}`,
      confirmText: '开始执行加固',
      danger: kickOtherDevices.value || setTwofa.value,
    })
    if (!ok || isUnmounted) return
    const aliveIds = new Set(store.accounts.map((a) => a.id))
    const targetIds = aliveIds.size > 0 ? snapshotIds.filter((id) => aliveIds.has(id)) : snapshotIds
    if (targetIds.length === 0) {
      toast('所选账号已失效，请重新勾选', 'error')
      return
    }
    const task = await api.startBatchSecurityHarden({
      account_ids: targetIds,
      hide_phone: hidePhone.value,
      restrict_group_invite: restrictGroupInvite.value,
      hide_last_seen: hideLastSeen.value,
      hide_forwards: hideForwards.value,
      archive_stranger_dms: archiveStrangerDms.value,
      hide_read_marks: hideReadMarks.value,
      default_ttl_days: ttlDays,
      account_ttl_days: accTtlDays,
      enable_sensitive_content: enableSensitiveContent.value,
      disable_contact_signup_notify: disableContactSignupNotify.value,
      kick_other_devices: kickOtherDevices.value,
      set_twofa: setTwofa.value,
      current_twofa_password: setTwofa.value ? currentTwofaPass.value : '',
      new_twofa_password: setTwofa.value ? newTwofaPass.value : '',
      twofa_hint: setTwofa.value ? twofaHint.value.trim() : '',
      interval: Math.floor(Math.max(0, Math.min(600, Number(interval.value) || 0))),
      concurrency: concurrency.value,
    })
    if (isUnmounted) return
    toast(`已启动批量安全加固任务（${targetIds.length} 个账号）`, 'success')
    currentTwofaPass.value = ''
    newTwofaPass.value = ''
    emit('close')
    store.detailTaskId = task.id
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '启动批量安全加固失败', 'error')
  } finally {
    if (!isUnmounted) submitting.value = false
  }
}

useEscapeKey(
  () => props.open && !submitting.value,
  () => emit('close'),
)
</script>

<template>
  <div
    v-if="open"
    class="modal-backdrop"
    role="dialog"
    aria-modal="true"
    @click.self="!submitting && emit('close')"
  >
    <div class="modal-panel flex max-h-[90dvh] w-full max-w-xl flex-col overflow-hidden">
      <div class="flex items-start justify-between gap-2 border-b border-[var(--line-subtle)] px-6 py-4">
        <div class="flex items-start gap-2.5">
          <div class="flex h-8 w-8 shrink-0 items-center justify-center rounded-[6px] bg-[var(--ink-field)] text-[var(--ink-field-text)]">
            <ShieldCheck class="h-4 w-4" />
          </div>
          <div>
            <h3 class="text-[15.5px] font-semibold text-[var(--ink)]">
              批量账号安全加固（已选 {{ accountIds.length }} 个账号）
            </h3>
            <p class="mt-0.5 text-xs text-[var(--muted)]">
              新号入库防反查、防拉垃圾群、防原卖家残留会话及批量统一云密码一条龙加固
            </p>
          </div>
        </div>
        <button class="btn btn-xs" :disabled="submitting" @click="emit('close')">关闭</button>
      </div>

      <div class="flex-1 space-y-4 overflow-y-auto px-6 py-4 text-xs">
        <!-- 场景化一键安全预设 -->
        <div class="flex flex-wrap items-center justify-between gap-2 rounded-[8px] border border-[var(--line-subtle)] bg-[var(--surface-alt)]/60 px-3 py-2.5">
          <span class="font-medium text-[var(--ink-secondary)]">快捷场景预设：</span>
          <div class="flex flex-wrap items-center gap-1.5">
            <button
              type="button"
              class="btn btn-xs"
              :class="activePreset === 'new_import' ? 'btn-primary' : ''"
              :disabled="submitting"
              title="适合新采购/刚导入的协议号：隐藏手机号、禁拉群、防休眠 18 个月并踢出原卖家残留设备"
              @click="applySecurityPreset('new_import')"
            >
              新号入库防封
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :class="activePreset === 'broadcast_stealth' ? 'btn-primary' : ''"
              :disabled="submitting"
              title="适合群发、搬运与采集矩阵号：高隐身 + 陌生人私聊自动归档静音 + 解锁敏感频道"
              @click="applySecurityPreset('broadcast_stealth')"
            >
              群发/搬运隐身
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :class="activePreset === 'support_desk' ? 'btn-primary' : ''"
              :disabled="submitting"
              title="适合客服承接与销售主号：保留陌生人私聊直达不归档，同时隐藏手机号并延长至 24 个月保号"
              @click="applySecurityPreset('support_desk')"
            >
              客服承接标准
            </button>
          </div>
        </div>

        <div class="space-y-2">
          <div class="font-semibold text-[var(--ink-secondary)]">1. Telegram 隐私防关联策略</div>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="hidePhone" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">隐藏手机号（设为无人可见）</div>
              <div class="text-[11px] text-[var(--muted)]">
                隐藏手机号展示并限制仅联系人可通过号码找到我，避免被同行反查关联
              </div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="restrictGroupInvite" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">禁止陌生人拉进群组 / 频道</div>
              <div class="text-[11px] text-[var(--muted)]">
                设为仅联系人可邀请入群，防止被恶意拉入涉黄/灰产垃圾群导致连带封号
              </div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="hideLastSeen" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">隐藏最后上线时间（设为无人可见）</div>
              <div class="text-[11px] text-[var(--muted)]">隐藏精确在线时间戳，降低批量运营号同步上线特征暴露</div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="hideForwards" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">隐藏转发消息来源链接（设为无人可见）</div>
              <div class="text-[11px] text-[var(--muted)]">
                阻止他人转发该账号消息时附带主页直达链接，显著降低推广号被跨群溯源恶意举报风险
              </div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="archiveStrangerDms" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">自动归档并静音陌生人新私聊</div>
              <div class="text-[11px] text-[var(--muted)]">
                开启 Telegram 全局陌生人防骚扰开关，所有非联系人私聊自动沉入归档夹并静音（适合群发/搬运/养号矩阵）
              </div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="hideReadMarks" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">隐藏私聊已读时间戳</div>
              <div class="text-[11px] text-[var(--muted)]">
                隐藏私聊消息精确阅读时间，降低后台自动化查看/拉取历史消息的行为特征
              </div>
            </div>
          </label>
          <div class="surface-muted flex flex-wrap items-center justify-between gap-2 rounded-[6px] p-3">
            <div>
              <div class="font-medium text-[var(--ink)]">新对话默认消息定时自毁（Auto-Delete TTL）</div>
              <div class="text-[11px] text-[var(--muted)]">
                对后续新建对话自动应用定时销毁周期，降低长期留存敏感记录风险
              </div>
            </div>
            <div class="w-44">
              <AppSelect v-model="defaultTtlChoice" :options="BATCH_TTL_OPTIONS" size="sm" />
            </div>
          </div>
          <div class="surface-muted flex flex-wrap items-center justify-between gap-2 rounded-[6px] p-3">
            <div>
              <div class="font-medium text-[var(--ink)]">离线防自动销号周期（Account Inactivity TTL）</div>
              <div class="text-[11px] text-[var(--muted)]">
                统一延长休眠号自动销毁期限（避免采购号默认为 1 个月不登录即被 Telegram 永久注销）
              </div>
            </div>
            <div class="w-48">
              <AppSelect v-model="accountTtlChoice" :options="BATCH_ACCOUNT_TTL_OPTIONS" size="sm" />
            </div>
          </div>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="enableSensitiveContent" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">批量解锁敏感频道/媒体过滤限制（Disable Filtering）</div>
              <div class="text-[11px] text-[var(--muted)]">
                解除 iOS/默认过滤导致的受限频道无法浏览、采集与搬运问题（若号段受地区锁定将自动跳过不中断任务）
              </div>
            </div>
          </label>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="disableContactSignupNotify" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div>
              <div class="font-medium text-[var(--ink)]">批量屏蔽「通讯录好友加入 Telegram」建聊通知</div>
              <div class="text-[11px] text-[var(--muted)]">
                开启静默后，通讯录新注册联系人不会再自动建聊刷屏污染收件箱与未读计数
              </div>
            </div>
          </label>
        </div>

        <div class="space-y-2 border-t border-[var(--line-subtle)] pt-3.5">
          <div class="font-semibold text-[var(--ink-secondary)]">2. 设备会话清理与两步验证（2FA）</div>
          <label class="surface-muted flex cursor-pointer items-start gap-2.5 rounded-[6px] p-3">
            <input v-model="kickOtherDevices" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-1.5 font-medium text-[var(--ink)]">
                <Laptop class="h-3.5 w-3.5 text-amber-600 dark:text-amber-400" />
                一键踢出全部其他在线设备
              </div>
              <div class="text-[11px] text-[var(--muted)]">
                撤销除当前协议号会话外的所有历史登录终端（注：Telegram 限制新登会话 24 小时后才可踢出旧设备）
              </div>
            </div>
          </label>

          <div class="surface-muted space-y-2.5 rounded-[6px] p-3">
            <label class="flex cursor-pointer items-start gap-2.5">
              <input v-model="setTwofa" type="checkbox" class="mt-0.5 rounded" :disabled="submitting" />
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-1.5 font-medium text-[var(--ink)]">
                  <KeyRound class="h-3.5 w-3.5 text-[var(--accent)]" />
                  批量统一设置 / 更新两步验证（2FA）云密码
                </div>
                <div class="text-[11px] text-[var(--muted)]">
                  密码仅驻留进程短期内存令牌并于任务结束即刻擦除，绝不写入数据库或日志
                </div>
              </div>
            </label>
            <form v-if="setTwofa" class="grid grid-cols-1 gap-2 pt-1 sm:grid-cols-2" @submit.prevent>
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">原 2FA 密码（未开启过可留空）</label>
                <input
                  v-model="currentTwofaPass"
                  type="password"
                  autocomplete="off"
                  class="input !bg-[var(--surface)] text-xs"
                  placeholder="无原密码留空"
                />
              </div>
              <div>
                <label class="mb-1 block text-[11px] text-[var(--muted)]">目标新 2FA 密码（≥ 4 位）</label>
                <input
                  v-model="newTwofaPass"
                  type="password"
                  autocomplete="new-password"
                  class="input !bg-[var(--surface)] text-xs"
                  placeholder="请输入新 2FA 云密码"
                />
              </div>
              <div class="sm:col-span-2">
                <label class="mb-1 block text-[11px] text-[var(--muted)]">密码提示语（可选）</label>
                <input
                  v-model="twofaHint"
                  class="input !bg-[var(--surface)] text-xs"
                  placeholder="如：团队统一密码"
                />
              </div>
            </form>
          </div>
        </div>

        <div class="grid grid-cols-2 gap-3 border-t border-[var(--line-subtle)] pt-3">
          <div>
            <label class="mb-1 block font-medium text-[var(--ink-secondary)]">单号间隔（秒）</label>
            <input v-model.number="interval" type="number" min="0" max="600" class="input tabular-nums" />
          </div>
          <div>
            <label class="mb-1 block font-medium text-[var(--ink-secondary)]">执行并发数</label>
            <AppSelect
              v-model="concurrency"
              :options="[
                { value: 1, label: '1 并发（最稳妥）' },
                { value: 2, label: '2 并发（独立代理推荐）' },
                { value: 3, label: '3 并发' },
              ]"
              tabular
            />
          </div>
        </div>
      </div>

      <div class="flex items-center justify-between gap-2 border-t border-[var(--line-subtle)] px-6 py-3.5">
        <span class="flex items-center gap-1 text-[11px] text-[var(--muted)]">
          <ShieldOff class="h-3.5 w-3.5" />
          仅超级管理员可执行批量安全加固
        </span>
        <div class="flex items-center gap-2">
          <button class="btn" :disabled="submitting" @click="emit('close')">取消</button>
          <button class="btn btn-primary" :disabled="submitting || accountIds.length === 0 || armedPoliciesCount === 0" @click="submitHarden">
            {{ submitting ? '提交中…' : `立即开始加固 (${armedPoliciesCount} 项)` }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
