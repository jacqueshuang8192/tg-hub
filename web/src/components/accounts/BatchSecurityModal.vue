<script setup lang="ts">
/**
 * 批量账号安全加固弹窗（一键应用隐私保护、踢出其他旧设备与统一设置 2FA 云密码）。
 *
 * 2FA 密码仅提交至后端短期进程内存令牌，绝不写入数据库、任务配置或操作日志。
 */
import { ref, watch } from 'vue'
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
const kickOtherDevices = ref(false)
const setTwofa = ref(false)
const currentTwofaPass = ref('')
const newTwofaPass = ref('')
const twofaHint = ref('')
const interval = ref(3)
const concurrency = ref(2)
const submitting = ref(false)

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
  if (
    !hidePhone.value &&
    !restrictGroupInvite.value &&
    !hideLastSeen.value &&
    !hideForwards.value &&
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
  if (kickOtherDevices.value) actions.push('踢出其他所有设备')
  if (setTwofa.value) actions.push('统一更新 2FA 云密码')

  const ok = await askConfirm({
    title: `确认批量安全加固（${props.accountIds.length} 个账号）`,
    message: `即将对所选 ${props.accountIds.length} 个账号执行：${actions.join('、')}。\n${kickOtherDevices.value ? '注意：踢出其他设备会立即下线该号在其他终端的登录态。\n' : ''}${setTwofa.value ? '请务必妥善记下您输入的新 2FA 云密码，系统出于安全考虑不会在数据库中保存明文密码。' : ''}`,
    confirmText: '开始执行加固',
    danger: kickOtherDevices.value || setTwofa.value,
  })
  if (!ok) return
  const targetIds = [...props.accountIds]
  if (targetIds.length === 0) {
    return toast('所选账号已失效，请重新勾选', 'error')
  }

  submitting.value = true
  try {
    const task = await api.startBatchSecurityHarden({
      account_ids: targetIds,
      hide_phone: hidePhone.value,
      restrict_group_invite: restrictGroupInvite.value,
      hide_last_seen: hideLastSeen.value,
      hide_forwards: hideForwards.value,
      kick_other_devices: kickOtherDevices.value,
      set_twofa: setTwofa.value,
      current_twofa_password: setTwofa.value ? currentTwofaPass.value : '',
      new_twofa_password: setTwofa.value ? newTwofaPass.value : '',
      twofa_hint: setTwofa.value ? twofaHint.value.trim() : '',
      interval: Math.max(0, Number(interval.value) || 0),
      concurrency: concurrency.value,
    })
    toast(`已启动批量安全加固任务（${props.accountIds.length} 个账号）`, 'success')
    currentTwofaPass.value = ''
    newTwofaPass.value = ''
    emit('close')
    store.detailTaskId = task.id
  } catch (e: any) {
    toast(e.message || '启动批量安全加固失败', 'error')
  } finally {
    submitting.value = false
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
            <div v-if="setTwofa" class="grid grid-cols-1 gap-2 pt-1 sm:grid-cols-2">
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
            </div>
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
          <button class="btn btn-primary" :disabled="submitting || accountIds.length === 0" @click="submitHarden">
            {{ submitting ? '提交中…' : '立即开始加固' }}
          </button>
        </div>
      </div>
    </div>
  </div>
</template>
