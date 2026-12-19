<script setup lang="ts">
/**
 * 通用话术模板与 Spintax 随机预览工具栏：支持一键插入模板、保存新模板及实时生成随机展开示例。
 */
import { computed, ref } from 'vue'
import { BookmarkPlus, BookOpen, Shuffle, Sparkles, Trash2, X } from 'lucide-vue-next'
import { api, type MessageTemplate } from '../api/client'
import { askConfirm, refreshTemplates, store, toast } from '../stores/app'
import AppSelect from './AppSelect.vue'

const props = defineProps<{
  modelValue: string
  category: 'broadcast' | 'direct'
}>()

const emit = defineEmits<{
  (e: 'update:modelValue', value: string): void
}>()

const showSaveModal = ref(false)
const showManageModal = ref(false)
const tplName = ref('')
const tplCategory = ref<'all' | 'broadcast' | 'direct'>(props.category)
const saving = ref(false)

const previewing = ref(false)
const previews = ref<string[]>([])

const availableTemplates = computed(() =>
  store.templates.filter((t) => t.category === 'all' || t.category === props.category),
)

const templateOptions = computed(() =>
  availableTemplates.value.map((t) => ({ value: t.id, label: t.name })),
)

const hasSpintax = computed(
  () => /\{[^{}]*\|[^{}]*\}/.test(props.modelValue) || props.modelValue.includes('{{rand4}}'),
)

function applyTemplate(id: string) {
  if (!id) return
  const found = store.templates.find((t) => t.id === id)
  if (found) {
    emit('update:modelValue', found.content)
    previews.value = []
    toast(`已套用模板「${found.name}」`, 'info')
  }
}

function openSave() {
  if (!props.modelValue.trim()) return toast('请先输入文案内容再保存为模板', 'error')
  tplName.value = ''
  tplCategory.value = props.category
  showSaveModal.value = true
}

async function submitSave() {
  if (!tplName.value.trim()) return toast('请输入模板名称', 'error')
  saving.value = true
  try {
    await api.saveTemplate({
      name: tplName.value.trim(),
      category: tplCategory.value,
      content: props.modelValue,
    })
    await refreshTemplates()
    showSaveModal.value = false
    toast('话术模板已保存', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    saving.value = false
  }
}

async function removeTemplate(tpl: MessageTemplate) {
  const ok = await askConfirm({
    title: '删除话术模板',
    message: `确定删除模板「${tpl.name}」？删除后无法恢复。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  try {
    await api.deleteTemplate(tpl.id)
    await refreshTemplates()
    toast('模板已删除', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  }
}

async function runPreview() {
  if (!props.modelValue.trim()) return
  previewing.value = true
  try {
    const res = await api.previewSpintax(props.modelValue, 3)
    previews.value = res.samples
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    previewing.value = false
  }
}

function insertExample() {
  const snippet = '{你好|您好|Hi}，'
  emit('update:modelValue', props.modelValue ? `${props.modelValue}${snippet}` : `${snippet}欢迎了解详情 #{{rand4}}`)
}
</script>

<template>
  <div class="space-y-2">
    <div class="flex flex-wrap items-center justify-between gap-2">
      <div class="flex flex-wrap items-center gap-1.5">
        <AppSelect
          :model-value="''"
          :options="templateOptions"
          :placeholder="`套用已存模板 (${availableTemplates.length})`"
          empty-text="暂无已存模板，可先点击右侧「存为模板」"
          size="xs"
          fit
          :menu-min-width="200"
          @change="applyTemplate"
        />
        <button type="button" class="btn btn-xs" @click="openSave">
          <BookmarkPlus class="h-3 w-3" />
          存为模板
        </button>
        <button
          v-if="store.templates.length > 0"
          type="button"
          class="btn btn-xs"
          @click="showManageModal = true"
        >
          <BookOpen class="h-3 w-3" />
          管理 ({{ store.templates.length }})
        </button>
      </div>

      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="btn btn-ghost btn-xs !text-slate-500"
          title="插入 Spintax 随机词示例"
          @click="insertExample"
        >
          <Sparkles class="h-3 w-3" />
          支持 <code class="mono">{词A|词B}</code> / <code class="mono" v-pre>{{rand4}}</code>
        </button>
        <button
          v-if="hasSpintax"
          type="button"
          class="btn btn-xs"
          :disabled="previewing"
          @click="runPreview"
        >
          <Shuffle class="h-3 w-3" />
          {{ previewing ? '生成中…' : '预览随机效果' }}
        </button>
      </div>
    </div>

    <div
      v-if="previews.length > 0"
      class="surface-muted space-y-1.5 px-3 py-2.5 text-xs"
    >
      <div class="flex items-center justify-between">
        <span class="font-medium text-slate-600">随机发送效果预览（每次发送独立抽取）</span>
        <button
          type="button"
          class="text-slate-400 hover:text-slate-700"
          @click="previews = []"
        >
          <X class="h-3.5 w-3.5" />
        </button>
      </div>
      <div
        v-for="(sample, idx) in previews"
        :key="idx"
        class="rounded-md bg-[var(--surface)] px-2.5 py-1.5 text-[var(--ink-secondary)] whitespace-pre-wrap break-words"
      >
        <span class="mr-1.5 text-[11px] font-semibold text-[#1e56d9]">#{{ idx + 1 }}</span>{{ sample }}
      </div>
    </div>

    <!-- Save Template Modal -->
    <div
      v-if="showSaveModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showSaveModal = false"
    >
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-slate-900">保存为话术模板</h3>
        <p class="mt-1 text-xs text-slate-500">保存到本地数据库后，可在群发与私信页面随时一键套用。</p>
        <div class="mt-4 space-y-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">模板名称</label>
            <input v-model="tplName" class="input" placeholder="例如：新品推广开场白" @keyup.enter="submitSave" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-slate-600">适用范围</label>
            <div class="segmented">
              <button
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'all' }"
                @click="tplCategory = 'all'"
              >
                通用
              </button>
              <button
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'broadcast' }"
                @click="tplCategory = 'broadcast'"
              >
                仅群发
              </button>
              <button
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'direct' }"
                @click="tplCategory = 'direct'"
              >
                仅私信
              </button>
            </div>
          </div>
        </div>
        <div class="mt-5 flex justify-end gap-2">
          <button type="button" class="btn btn-sm" @click="showSaveModal = false">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="saving" @click="submitSave">
            {{ saving ? '保存中…' : '保存模板' }}
          </button>
        </div>
      </div>
    </div>

    <!-- Manage Templates Modal -->
    <div
      v-if="showManageModal"
      class="modal-backdrop"
      role="dialog"
      aria-modal="true"
      @click.self="showManageModal = false"
    >
      <div class="modal-panel flex max-h-[80dvh] w-full max-w-lg flex-col overflow-hidden">
        <div class="flex items-center justify-between border-b border-[var(--line-subtle)] px-5 py-4">
          <h3 class="text-[15px] font-semibold text-slate-900">管理已存话术模板</h3>
          <button type="button" class="btn btn-xs" @click="showManageModal = false">关闭</button>
        </div>
        <div class="flex-1 divide-y divide-slate-100 overflow-y-auto px-5">
          <div v-if="store.templates.length === 0" class="py-10 text-center text-xs text-slate-400">
            暂无已保存的模板
          </div>
          <div v-for="t in store.templates" :key="t.id" class="flex items-start justify-between gap-3 py-3">
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <span class="font-medium text-slate-900">{{ t.name }}</span>
                <span class="badge badge-gray">
                  {{ t.category === 'broadcast' ? '群发' : t.category === 'direct' ? '私信' : '通用' }}
                </span>
              </div>
              <p class="mt-1 line-clamp-2 whitespace-pre-wrap text-xs text-slate-500">{{ t.content }}</p>
            </div>
            <div class="flex shrink-0 items-center gap-1.5">
              <button
                type="button"
                class="btn btn-primary btn-xs"
                @click="
                  () => {
                    emit('update:modelValue', t.content)
                    showManageModal = false
                    toast(`已套用「${t.name}」`, 'info')
                  }
                "
              >
                套用
              </button>
              <button type="button" class="btn btn-danger btn-xs" @click="removeTemplate(t)">
                <Trash2 class="h-3 w-3" />
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  </div>
</template>
