<script setup lang="ts">
/**
 * 账号分组标签单号编辑、批量流转与全库标签治理弹窗组件。
 *
 * - 单号模式：覆写指定账号标签；
 * - 批量模式：对已勾选账号执行「追加」「覆盖」「移除」与「标签流转（原子切换）」；
 * - 全库治理模式：跨页一键重命名/合并相似标签（可选同步更新定时计划、子账号与 API Key 权限白名单）或全库移除失效标签。
 */
import { computed, onBeforeUnmount, ref, watch } from 'vue'
import { ArrowRightLeft, Pencil, Tag, Trash2 } from 'lucide-vue-next'
import { api, type AccountRecord } from '../../api/client'
import { askConfirm, refreshAccountRoles, store, toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  open: boolean
  targetAccount: AccountRecord | null
  selectedAccountIds: string[]
  allTagsWithCounts: { tag: string; count: number }[]
  initialTab?: 'batch' | 'manage'
}>()

const emit = defineEmits<{
  (e: 'close'): void
  (e: 'tag-changed', payload: { action: 'rename' | 'delete'; fromTag: string; toTag: string }): void
}>()

const activePanel = ref<'batch' | 'manage'>('batch')
const tagBatchMode = ref<'add' | 'set' | 'remove' | 'replace'>('add')
const tagDraftText = ref('')
const tagRemoveDraftText = ref('')
const tagBusy = ref(false)

// 全库标签治理状态
const manageFromTag = ref('')
const manageToTag = ref('')
const syncReferences = ref(true)
const manageBusy = ref(false)
let isUnmounted = false

onBeforeUnmount(() => {
  isUnmounted = true
})

useEscapeKey(
  () => props.open && !tagBusy.value && !manageBusy.value,
  () => {
    if (!props.targetAccount && activePanel.value === 'manage' && manageFromTag.value) {
      manageFromTag.value = ''
      manageToTag.value = ''
      return
    }
    emit('close')
  },
)

const isAdmin = computed(() => store.role === 'admin')
const otherMergeTargets = computed(() =>
  props.allTagsWithCounts.filter(
    (item) => item.tag.toLowerCase() !== manageFromTag.value.trim().toLowerCase(),
  ),
)

/** 内存级跨模块标签引用预览：在改名/合并/删除前直观提示该标签被多少定时计划、角色热备、自动回复或新号孵化设置引用。 */
const tagRefPreviewMap = computed(() => {
  const norm = (s?: string) => (s || '').trim().replace(/^#+/, '').trim().toLowerCase()
  const out = new Map<string, string[]>()
  for (const item of props.allTagsWithCounts) {
    const key = norm(item.tag)
    if (!key) continue
    let roles = 0
    let schedules = 0
    let rules = 0
    let nurture = false
    for (const r of store.accountRoles) {
      if (norm(r.standby_tag) === key || norm(r.invite_standby_tag) === key) roles += 1
    }
    for (const j of store.schedules) {
      const pl = (j.payload || {}) as Record<string, any>
      const arrHit = ['account_tags', 'bot_tags'].some(
        (k) => Array.isArray(pl[k]) && pl[k].some((x: any) => norm(String(x)) === key),
      )
      const strHit = ['standby_tag', 'graduate_remove_tag', 'graduate_add_tag'].some(
        (k) => typeof pl[k] === 'string' && norm(pl[k]) === key,
      )
      if (arrHit || strHit) schedules += 1
    }
    for (const r of store.autoReplyRules) {
      if ((r.account_tags || []).some((t) => norm(t) === key)) rules += 1
    }
    if (
      norm(store.settings?.auto_nurture_tag) === key ||
      norm(store.settings?.auto_nurture_graduate_tag) === key
    ) {
      nurture = true
    }
    const chips: string[] = []
    if (roles > 0) chips.push(`角色 ${roles}`)
    if (schedules > 0) chips.push(`定时 ${schedules}`)
    if (rules > 0) chips.push(`自回 ${rules}`)
    if (nurture) chips.push('孵化配置')
    if (chips.length > 0) out.set(key, chips)
  }
  return out
})

function tagRefChips(tag: string): string[] {
  return tagRefPreviewMap.value.get(tag.trim().replace(/^#+/, '').trim().toLowerCase()) || []
}

watch(
  () => [props.open, props.targetAccount?.id, props.initialTab],
  ([isOpen]) => {
    if (!isOpen) return
    manageFromTag.value = ''
    manageToTag.value = ''
    syncReferences.value = true
    if (props.targetAccount) {
      activePanel.value = 'batch'
      tagBatchMode.value = 'set'
      tagDraftText.value = (props.targetAccount.tags || []).join(', ')
      tagRemoveDraftText.value = ''
    } else {
      activePanel.value =
        props.initialTab === 'manage' || props.selectedAccountIds.length === 0 ? 'manage' : 'batch'
      tagBatchMode.value = 'add'
      tagDraftText.value = ''
      tagRemoveDraftText.value = ''
    }
  },
)

watch(
  () => props.selectedAccountIds.length,
  (len) => {
    if (props.open && !props.targetAccount && len === 0 && activePanel.value === 'batch') {
      activePanel.value = 'manage'
    }
  },
)

watch(
  () => props.allTagsWithCounts,
  (list) => {
    if (
      manageFromTag.value &&
      !list.some((item) => item.tag.toLowerCase() === manageFromTag.value.trim().toLowerCase())
    ) {
      manageFromTag.value = ''
      manageToTag.value = ''
    }
  },
)

function parseTagInput(raw: string): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  for (const seg of raw.split(/[\n,，;；]+/)) {
    const clean = seg
      .trim()
      .replace(/^#+/, '')
      .replace(/[\x00-\x1f\x7f]/g, '')
      .trim()
    if (!clean) continue
    const lower = clean.toLowerCase()
    if (!seen.has(lower)) {
      seen.add(lower)
      out.push(clean)
    }
  }
  return out
}

function hasInvalidOnlyTagText(raw: string, parsed: string[]): boolean {
  return raw.trim().length > 0 && parsed.length === 0
}

function appendTagChipToDraft(tag: string, target: 'main' | 'remove' = 'main') {
  const refTarget = target === 'remove' ? tagRemoveDraftText : tagDraftText
  const cur = parseTagInput(refTarget.value)
  if (!cur.some((t) => t.toLowerCase() === tag.toLowerCase())) {
    cur.push(tag)
  }
  refTarget.value = cur.join(', ')
}

function startRenameTag(tag: string) {
  manageFromTag.value = tag
  manageToTag.value = ''
}

async function submitTagsModal() {
  if (tagBusy.value) return
  if (!props.targetAccount && props.selectedAccountIds.length === 0) {
    return toast('请先勾选至少一个账号', 'error')
  }
  const tags = parseTagInput(tagDraftText.value)
  const removeTags = parseTagInput(tagRemoveDraftText.value)
  if (hasInvalidOnlyTagText(tagDraftText.value, tags)) {
    return toast('标签内容无效（不能仅包含 #、分隔符或控制字符；如需清空请留空输入框）', 'error')
  }
  if (!props.targetAccount && tagBatchMode.value === 'replace' && hasInvalidOnlyTagText(tagRemoveDraftText.value, removeTags)) {
    return toast('待移除旧标签内容无效（不能仅包含 #、分隔符或控制字符）', 'error')
  }
  if (!props.targetAccount && tagBatchMode.value === 'replace') {
    if (tags.length === 0 && removeTags.length === 0) {
      return toast('标签流转请至少填写要移除的旧标签或要追加的新标签', 'error')
    }
  } else if (!props.targetAccount && tagBatchMode.value !== 'set' && tags.length === 0) {
    return toast('请输入至少一个标签名称', 'error')
  }
  const targetAcc = props.targetAccount
  const targetIds = [...props.selectedAccountIds]
  const mode = tagBatchMode.value
  tagBusy.value = true
  try {
    if (targetAcc) {
      await api.updateAccountTags(targetAcc.id, tags)
      if (isUnmounted) return
      toast(`已更新 ${targetAcc.phone} 的分组标签`, 'success')
    } else {
      const res = await api.batchUpdateTags(
        targetIds,
        mode,
        tags,
        mode === 'replace' ? removeTags : [],
      )
      if (isUnmounted) return
      toast(
        mode === 'replace'
          ? `已完成 ${res.updated} 个账号的标签流转`
          : `已批量更新 ${res.updated} 个账号的分组标签`,
        'success',
      )
    }
    emit('close')
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '保存标签失败', 'error')
  } finally {
    if (!isUnmounted) tagBusy.value = false
  }
}

async function submitRenameTag() {
  if (manageBusy.value) return
  const from = manageFromTag.value.trim().replace(/^#+/, '').trim()
  const to = manageToTag.value.trim().replace(/^#+/, '').trim()
  if (!from) return toast('请先选择需要改名或合并的原标签', 'error')
  if (!to) return toast('请输入改名或合并后的目标标签名称', 'error')
  if (from === to) return toast('目标标签与原标签相同，无需修改', 'error')
  manageBusy.value = true
  try {
    const res = await api.manageAccountTag({
      action: 'rename',
      from_tag: from,
      to_tag: to,
      sync_references: syncReferences.value,
    })
    if (isUnmounted) return
    const extras: string[] = []
    if ((res.updated_bots || 0) > 0) extras.push(`${res.updated_bots} 个托管 Bot`)
    if ((res.updated_rules || 0) > 0) extras.push(`${res.updated_rules} 条自动回复规则`)
    if (res.updated_schedules > 0) extras.push(`${res.updated_schedules} 条定时计划`)
    if (res.updated_relay_presets > 0) extras.push(`${res.updated_relay_presets} 条搬运预设`)
    if ((res.updated_roles || 0) > 0) extras.push(`${res.updated_roles} 套账号角色热备池`)
    if ((res.updated_settings_nurture || 0) > 0) extras.push('新号自动孵化设置')
    if (res.updated_users > 0) extras.push(`${res.updated_users} 个子账号权限`)
    if (res.updated_api_keys > 0) extras.push(`${res.updated_api_keys} 个 API Key`)
    const extraText = extras.length > 0 ? `，同步更新 ${extras.join('、')}` : ''
    toast(
      `已将 #${res.from_tag} 改名/合并为 #${res.to_tag}（更新 ${res.updated_accounts} 个账号${extraText}）`,
      'success',
    )
    if ((res.updated_roles || 0) > 0) {
      void refreshAccountRoles().catch(() => {})
    }
    if ((res.updated_settings_nurture || 0) > 0) {
      void api.getSettings().then((s) => { store.settings = s }).catch(() => {})
    }
    emit('tag-changed', { action: 'rename', fromTag: res.from_tag, toTag: res.to_tag })
    manageFromTag.value = ''
    manageToTag.value = ''
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '标签改名/合并失败', 'error')
  } finally {
    if (!isUnmounted) manageBusy.value = false
  }
}

async function submitDeleteTag(tag: string, count: number) {
  if (manageBusy.value) return
  manageBusy.value = true
  try {
    const ok = await askConfirm({
      title: `全库移除标签 #${tag}`,
      message: `将从当前可见的 ${count} 个账号上移除分组标签 #${tag}（账号本身及其余标签不受影响）。\n为防权限意外扩大，本操作不会自动清空定时计划或子账号权限白名单。确认继续？`,
      confirmText: '确认全库移除',
      danger: true,
    })
    if (!ok || isUnmounted) return
    const res = await api.manageAccountTag({
      action: 'delete',
      from_tag: tag,
      sync_references: false,
    })
    if (isUnmounted) return
    const warns: string[] = []
    if ((res.remaining_bot_refs || 0) > 0) warns.push(`${res.remaining_bot_refs} 个托管 Bot`)
    if ((res.remaining_rule_refs || 0) > 0) warns.push(`${res.remaining_rule_refs} 条自动回复规则`)
    if (res.remaining_schedule_refs > 0) warns.push(`${res.remaining_schedule_refs} 条定时计划`)
    if (res.remaining_relay_preset_refs > 0) warns.push(`${res.remaining_relay_preset_refs} 条搬运预设`)
    if ((res.remaining_role_refs || 0) > 0) warns.push(`${res.remaining_role_refs} 套账号角色热备池`)
    if ((res.remaining_settings_refs || 0) > 0) warns.push('新号自动孵化设置')
    if (res.remaining_user_refs > 0) warns.push(`${res.remaining_user_refs} 个子账号权限`)
    if (res.remaining_api_key_refs > 0) warns.push(`${res.remaining_api_key_refs} 个 API Key`)
    const warnText = warns.length > 0 ? `（另有 ${warns.join('、')} 仍引用此标签，请按需核查）` : ''
    toast(`已从 ${res.updated_accounts} 个账号移除标签 #${res.from_tag}${warnText}`, 'success')
    emit('tag-changed', { action: 'delete', fromTag: res.from_tag, toTag: '' })
    if (manageFromTag.value.toLowerCase() === tag.toLowerCase()) {
      manageFromTag.value = ''
      manageToTag.value = ''
    }
  } catch (e: any) {
    if (!isUnmounted) toast(e?.message || '移除标签失败', 'error')
  } finally {
    if (!isUnmounted) manageBusy.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="!tagBusy && !manageBusy && emit('close')">
    <div class="modal-panel w-full max-w-lg space-y-4 p-6">
      <div>
        <h3 class="text-[16px] font-semibold text-[var(--ink)]">
          {{
            targetAccount
              ? `编辑账号标签 · ${targetAccount.phone}`
              : activePanel === 'manage'
                ? '全库账号标签治理（改名 / 合并 / 移除）'
                : `批量设置账号标签（已选 ${selectedAccountIds.length} 个）`
          }}
        </h3>
        <p class="mt-1 text-xs text-[var(--muted)]">
          {{
            !targetAccount && activePanel === 'manage'
              ? '跨页一键重命名、合并重复标签或移除过期活动标签，避免逐页勾选；改名时支持同步更新定时计划与权限引用。'
              : '使用逗号或换行分隔多个标签（例如：美国号, 养号池, 群发主力）。单号最多 12 个标签。'
          }}
        </p>
      </div>

      <!-- 顶部主视图切换：勾选账号时允许在「批量打标」与「全库标签治理」间自由切换 -->
      <div v-if="!targetAccount && selectedAccountIds.length > 0" class="segmented w-full">
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': activePanel === 'batch' }"
          :disabled="tagBusy || manageBusy"
          @click="activePanel = 'batch'"
        >
          已选账号批量 ({{ selectedAccountIds.length }})
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': activePanel === 'manage' }"
          :disabled="tagBusy || manageBusy"
          @click="activePanel = 'manage'"
        >
          全库标签治理 ({{ allTagsWithCounts.length }})
        </button>
      </div>

      <!-- 全库标签治理面板 -->
      <div v-if="!targetAccount && activePanel === 'manage'" class="space-y-3.5">
        <div
          v-if="allTagsWithCounts.length === 0"
          class="rounded-[6px] border border-dashed border-[var(--line-subtle)] bg-[var(--surface-alt)] px-4 py-8 text-center"
        >
          <Tag class="mx-auto h-6 w-6 text-[var(--muted)]" />
          <p class="mt-2 text-xs font-medium text-[var(--ink-secondary)]">暂无可治理的账号分组标签</p>
          <p class="mt-1 text-[11px] text-[var(--muted)]">
            为账号添加标签（如：北美号、养号池、群发主力）后，即可在此一键全库改名、合并或移除。
          </p>
        </div>

        <template v-else>
          <div class="max-h-60 divide-y divide-[var(--line-subtle)] overflow-y-auto rounded-[6px] border border-[var(--line-subtle)]">
            <div
              v-for="item in allTagsWithCounts"
              :key="item.tag"
              class="flex items-center justify-between gap-2 px-3 py-2 text-xs transition-colors"
              :class="
                manageFromTag === item.tag
                  ? 'bg-[var(--accent-soft)]'
                  : 'hover:bg-[var(--surface-hover)]'
              "
            >
              <div class="flex min-w-0 flex-wrap items-center gap-1.5">
                <span class="truncate font-medium text-[var(--ink)]">#{{ item.tag }}</span>
                <span class="badge badge-gray tabular-nums shrink-0">{{ item.count }} 号</span>
                <span
                  v-for="refLabel in tagRefChips(item.tag)"
                  :key="refLabel"
                  class="badge badge-blue !px-1.5 !py-0 !text-[10px] shrink-0"
                  title="改名/合并时勾选联动将同步更新此引用"
                >
                  {{ refLabel }}
                </span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <button
                  type="button"
                  class="btn btn-xs"
                  :disabled="manageBusy"
                  @click="startRenameTag(item.tag)"
                >
                  <Pencil class="h-3 w-3" />
                  改名 / 合并
                </button>
                <button
                  type="button"
                  class="btn btn-ghost btn-xs text-rose-700 hover:bg-rose-500/10 dark:text-rose-300"
                  :disabled="manageBusy"
                  title="从当前可见全部账号中移除此标签"
                  @click="submitDeleteTag(item.tag, item.count)"
                >
                  <Trash2 class="h-3 w-3" />
                  移除
                </button>
              </div>
            </div>
          </div>

          <div
            v-if="manageFromTag"
            class="space-y-3 rounded-[6px] border border-[var(--line-subtle)] bg-[var(--surface-alt)] p-3.5"
          >
            <div class="flex items-center justify-between gap-2 text-xs">
              <span class="inline-flex items-center gap-1.5 font-semibold text-[var(--ink)]">
                <ArrowRightLeft class="h-3.5 w-3.5 text-[var(--accent)]" />
                重命名或合并标签：<code>#{{ manageFromTag }}</code>
              </span>
              <button
                type="button"
                class="text-[11px] text-[var(--muted)] hover:text-[var(--ink)] disabled:opacity-40"
                :disabled="manageBusy"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                取消选中
              </button>
            </div>
            <div>
              <label class="mb-1 block text-[11.5px] font-medium text-[var(--ink-secondary)]">
                新标签名称（输入其他已有标签名将自动合并去重）
              </label>
              <input
                v-model="manageToTag"
                class="input"
                maxlength="24"
                placeholder="例如：北美主力"
                @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitRenameTag() } }"
              />
            </div>
            <div v-if="otherMergeTargets.length > 0" class="space-y-1">
              <div class="text-[11px] text-[var(--muted)]">快速合并到已有标签：</div>
              <div class="flex flex-wrap gap-1.5">
                <button
                  v-for="item in otherMergeTargets.slice(0, 12)"
                  :key="`merge-${item.tag}`"
                  type="button"
                  class="cursor-pointer rounded-[4px] bg-[var(--surface)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)] disabled:opacity-50"
                  :disabled="manageBusy"
                  @click="manageToTag = item.tag"
                >
                  → #{{ item.tag }}
                </button>
              </div>
            </div>
            <label class="flex cursor-pointer items-center gap-2 text-[11.5px] text-[var(--ink-secondary)]">
              <input v-model="syncReferences" type="checkbox" :disabled="manageBusy" />
              <span>
                {{
                  isAdmin
                    ? '同步更新定时计划、搬运热备预设、子账号与 API Key 中的旧标签引用'
                    : '同步更新本组定时计划与搬运热备预设中的旧标签引用'
                }}
              </span>
            </label>
            <div class="flex justify-end gap-2">
              <button
                type="button"
                class="btn btn-sm"
                :disabled="manageBusy"
                @click="manageFromTag = ''; manageToTag = ''"
              >
                重置
              </button>
              <button
                type="button"
                class="btn btn-primary btn-sm"
                :disabled="manageBusy || !manageToTag.trim()"
                @click="submitRenameTag"
              >
                {{ manageBusy ? '处理中…' : '确认改名 / 合并' }}
              </button>
            </div>
          </div>
        </template>

        <div class="flex justify-end pt-1">
          <button type="button" class="btn" :disabled="manageBusy" @click="emit('close')">关闭</button>
        </div>
      </div>

      <!-- 单号编辑 / 勾选账号批量操作面板 -->
      <template v-else>
        <div v-if="!targetAccount" class="segmented w-full">
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'add' }"
            :disabled="tagBusy"
            @click="tagBatchMode = 'add'"
          >
            追加标签
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'set' }"
            :disabled="tagBusy"
            @click="tagBatchMode = 'set'"
          >
            覆盖为指定
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'remove' }"
            :disabled="tagBusy"
            @click="tagBatchMode = 'remove'"
          >
            移除指定
          </button>
          <button
            type="button"
            class="segmented-btn flex-1"
            :class="{ 'segmented-btn-active': tagBatchMode === 'replace' }"
            :disabled="tagBusy"
            @click="tagBatchMode = 'replace'"
          >
            标签流转
          </button>
        </div>

        <div v-if="!targetAccount && tagBatchMode === 'replace'" class="space-y-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
              第一步：移除旧标签（逗号分隔，如：新号, 养号期）
            </label>
            <input
              v-model="tagRemoveDraftText"
              class="input"
              placeholder="例如：新号, 待养号"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitTagsModal() } }"
            />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">
              第二步：追加新标签（逗号分隔，如：群发主力, 客服专号）
            </label>
            <input
              v-model="tagDraftText"
              class="input"
              placeholder="例如：群发主力"
              @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitTagsModal() } }"
            />
          </div>
          <p class="text-[11px] text-[var(--muted)]">
            一步完成号池生命周期流转（如「新号毕业 → 主力」），账号的其他既有标签保持不变。
          </p>
        </div>

        <div v-else>
          <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">标签列表</label>
          <input
            v-model="tagDraftText"
            class="input"
            placeholder="例如：北美号, 老号, 客服专号"
            @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitTagsModal() } }"
          />
        </div>

        <div v-if="allTagsWithCounts.length > 0" class="space-y-1.5">
          <div class="text-[11px] font-medium text-[var(--muted)]">
            {{
              !targetAccount && tagBatchMode === 'replace'
                ? '点击「- 标签」填入移除框，「+ 标签」填入追加新标签框：'
                : '点击已有标签快速填入：'
            }}
          </div>
          <div class="flex flex-wrap gap-1.5">
            <template v-if="!targetAccount && tagBatchMode === 'replace'">
              <button
                v-for="item in allTagsWithCounts"
                :key="`rm-${item.tag}`"
                type="button"
                class="cursor-pointer rounded-[4px] bg-rose-500/10 px-2 py-0.5 text-[11px] font-medium text-rose-700 hover:bg-rose-500/20 disabled:opacity-50 dark:text-rose-300"
                :disabled="tagBusy"
                title="填入要移除的旧标签"
                @click="appendTagChipToDraft(item.tag, 'remove')"
              >
                - {{ item.tag }}
              </button>
              <button
                v-for="item in allTagsWithCounts"
                :key="`add-${item.tag}`"
                type="button"
                class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)] disabled:opacity-50"
                :disabled="tagBusy"
                title="填入要追加的新标签"
                @click="appendTagChipToDraft(item.tag, 'main')"
              >
                + {{ item.tag }}
              </button>
            </template>
            <template v-else>
              <button
                v-for="item in allTagsWithCounts"
                :key="item.tag"
                type="button"
                class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)] disabled:opacity-50"
                :disabled="tagBusy"
                @click="appendTagChipToDraft(item.tag, 'main')"
              >
                + {{ item.tag }}
              </button>
            </template>
          </div>
        </div>

        <div class="flex justify-end gap-2 pt-1">
          <button class="btn" :disabled="tagBusy" @click="emit('close')">取消</button>
          <button class="btn btn-primary" :disabled="tagBusy || (!targetAccount && selectedAccountIds.length === 0)" @click="submitTagsModal">
            {{ tagBusy ? '保存中…' : '确认保存' }}
          </button>
        </div>
      </template>
    </div>
  </div>
</template>
