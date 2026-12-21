<script setup lang="ts">
/**
 * 账号分组标签单号编辑与批量流转弹窗组件。
 *
 * 支持单号覆写，以及多选账号的「追加」「覆盖」「移除」与「标签流转（移除旧标签 + 追加新标签原子切换）」。
 */
import { ref, watch } from 'vue'
import { api, type AccountRecord } from '../../api/client'
import { toast } from '../../stores/app'
import { useEscapeKey } from '../../composables/useEscapeKey'

const props = defineProps<{
  open: boolean
  targetAccount: AccountRecord | null
  selectedAccountIds: string[]
  allTagsWithCounts: { tag: string; count: number }[]
}>()

const emit = defineEmits<{ (e: 'close'): void }>()
useEscapeKey(
  () => props.open,
  () => emit('close'),
)

const tagBatchMode = ref<'add' | 'set' | 'remove' | 'replace'>('add')
const tagDraftText = ref('')
const tagRemoveDraftText = ref('')
const tagBusy = ref(false)

watch(
  () => [props.open, props.targetAccount?.id],
  ([isOpen]) => {
    if (!isOpen) return
    if (props.targetAccount) {
      tagBatchMode.value = 'set'
      tagDraftText.value = (props.targetAccount.tags || []).join(', ')
      tagRemoveDraftText.value = ''
    } else {
      tagBatchMode.value = 'add'
      tagDraftText.value = ''
      tagRemoveDraftText.value = ''
    }
  },
)

function parseTagInput(raw: string): string[] {
  return raw
    .split(/[\n,，;；]+/)
    .map((s) => s.trim())
    .filter(Boolean)
}

function appendTagChipToDraft(tag: string, target: 'main' | 'remove' = 'main') {
  const refTarget = target === 'remove' ? tagRemoveDraftText : tagDraftText
  const cur = parseTagInput(refTarget.value)
  if (!cur.some((t) => t.toLowerCase() === tag.toLowerCase())) {
    cur.push(tag)
  }
  refTarget.value = cur.join(', ')
}

async function submitTagsModal() {
  const tags = parseTagInput(tagDraftText.value)
  const removeTags = parseTagInput(tagRemoveDraftText.value)
  if (!props.targetAccount && tagBatchMode.value === 'replace') {
    if (tags.length === 0 && removeTags.length === 0) {
      return toast('标签流转请至少填写要移除的旧标签或要追加的新标签', 'error')
    }
  } else if (!props.targetAccount && tagBatchMode.value !== 'set' && tags.length === 0) {
    return toast('请输入至少一个标签名称', 'error')
  }
  tagBusy.value = true
  try {
    if (props.targetAccount) {
      await api.updateAccountTags(props.targetAccount.id, tags)
      toast(`已更新 ${props.targetAccount.phone} 的分组标签`, 'success')
    } else {
      const res = await api.batchUpdateTags(
        props.selectedAccountIds,
        tagBatchMode.value,
        tags,
        tagBatchMode.value === 'replace' ? removeTags : [],
      )
      toast(
        tagBatchMode.value === 'replace'
          ? `已完成 ${res.updated} 个账号的标签流转`
          : `已批量更新 ${res.updated} 个账号的分组标签`,
        'success',
      )
    }
    emit('close')
  } catch (e: any) {
    toast(e.message || '保存标签失败', 'error')
  } finally {
    tagBusy.value = false
  }
}
</script>

<template>
  <div v-if="open" class="modal-backdrop" role="dialog" aria-modal="true" @click.self="emit('close')">
    <div class="modal-panel w-full max-w-md space-y-4 p-6">
      <div>
        <h3 class="text-[16px] font-semibold text-[var(--ink)]">
          {{ targetAccount ? `编辑账号标签 · ${targetAccount.phone}` : `批量设置账号标签（已选 ${selectedAccountIds.length} 个）` }}
        </h3>
        <p class="mt-1 text-xs text-[var(--muted)]">
          使用逗号或换行分隔多个标签（例如：美国号, 养号池, 群发主力）。单号最多 12 个标签。
        </p>
      </div>

      <div v-if="!targetAccount" class="segmented w-full">
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': tagBatchMode === 'add' }"
          @click="tagBatchMode = 'add'"
        >
          追加标签
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': tagBatchMode === 'set' }"
          @click="tagBatchMode = 'set'"
        >
          覆盖为指定
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': tagBatchMode === 'remove' }"
          @click="tagBatchMode = 'remove'"
        >
          移除指定
        </button>
        <button
          type="button"
          class="segmented-btn flex-1"
          :class="{ 'segmented-btn-active': tagBatchMode === 'replace' }"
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
            @keyup.enter="submitTagsModal"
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
            @keyup.enter="submitTagsModal"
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
          @keyup.enter="submitTagsModal"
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
              class="cursor-pointer rounded-[4px] bg-rose-500/10 px-2 py-0.5 text-[11px] font-medium text-rose-700 hover:bg-rose-500/20 dark:text-rose-300"
              title="填入要移除的旧标签"
              @click="appendTagChipToDraft(item.tag, 'remove')"
            >
              - {{ item.tag }}
            </button>
            <button
              v-for="item in allTagsWithCounts"
              :key="`add-${item.tag}`"
              type="button"
              class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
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
              class="cursor-pointer rounded-[4px] bg-[var(--surface-alt)] px-2 py-0.5 text-[11px] font-medium text-[var(--ink-secondary)] hover:bg-[var(--accent-soft)] hover:text-[var(--accent)]"
              @click="appendTagChipToDraft(item.tag, 'main')"
            >
              + {{ item.tag }}
            </button>
          </template>
        </div>
      </div>

      <div class="flex justify-end gap-2 pt-1">
        <button class="btn" @click="emit('close')">取消</button>
        <button class="btn btn-primary" :disabled="tagBusy" @click="submitTagsModal">
          {{ tagBusy ? '保存中…' : '确认保存' }}
        </button>
      </div>
    </div>
  </div>
</template>
