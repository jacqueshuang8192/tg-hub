<script setup lang="ts">
/**
 * 通用话术模板与 Spintax 随机预览工具栏：支持一键插入模板、保存新模板及实时生成随机展开示例。
 */
import { computed, nextTick, ref, watch } from 'vue'
import { BookmarkPlus, BookOpen, Copy, Download, Pencil, Search, Shuffle, Sparkles, Trash2, Upload, X } from 'lucide-vue-next'
import { api, type MessageTemplate } from '../api/client'
import { useEscapeKey } from '../composables/useEscapeKey'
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
useEscapeKey(
  () => showSaveModal.value || showManageModal.value,
  () => {
    if (showSaveModal.value && !saving.value) showSaveModal.value = false
    else if (
      showManageModal.value &&
      !importingTemplates.value &&
      !batchDeletingTemplates.value &&
      !deletingTemplateId.value
    ) {
      showManageModal.value = false
    }
  },
)
const editingTemplateId = ref<string | null>(null)
const tplName = ref('')
const tplNameInputRef = ref<HTMLInputElement | null>(null)
const tplCategory = ref<'all' | 'broadcast' | 'direct'>(props.category)
const tplContent = ref('')
const saving = ref(false)
const importingTemplates = ref(false)
const deletingTemplateId = ref<string | null>(null)
const selectedTemplateIds = ref<string[]>([])
const batchDeletingTemplates = ref(false)
const tplImportInput = ref<HTMLInputElement | null>(null)
const manageSearch = ref('')
const manageCategory = ref<'all_filter' | 'all' | 'broadcast' | 'direct'>('all_filter')
const isManageMutationBusy = computed(
  () =>
    importingTemplates.value ||
    batchDeletingTemplates.value ||
    Boolean(deletingTemplateId.value),
)

const isSupport = computed(() => store.role === 'support')
function canModifyTemplate(t: MessageTemplate): boolean {
  return !isSupport.value || t.category === 'direct'
}

const previewing = ref(false)
const previews = ref<string[]>([])
let previewSeq = 0

watch(
  () => props.modelValue,
  () => {
    previewSeq += 1
    previews.value = []
  },
)

const availableTemplates = computed(() =>
  store.templates.filter((t) => t.category === 'all' || t.category === props.category),
)

const filteredManageTemplates = computed(() => {
  const q = manageSearch.value.trim().toLowerCase()
  return store.templates.filter((t) => {
    if (manageCategory.value !== 'all_filter' && t.category !== manageCategory.value) return false
    if (!q) return true
    return t.name.toLowerCase().includes(q) || t.content.toLowerCase().includes(q)
  })
})

const modifiableVisibleTemplates = computed(() =>
  filteredManageTemplates.value.filter((t) => canModifyTemplate(t)),
)
const selectedTplIdSet = computed(() => new Set(selectedTemplateIds.value))
const visibleSelectedTemplates = computed(() =>
  modifiableVisibleTemplates.value.filter((t) => selectedTplIdSet.value.has(t.id)),
)
const allModifiableVisibleSelected = computed(
  () =>
    modifiableVisibleTemplates.value.length > 0 &&
    modifiableVisibleTemplates.value.every((t) => selectedTplIdSet.value.has(t.id)),
)

function toggleSelectTemplate(id: string) {
  if (selectedTplIdSet.value.has(id)) {
    selectedTemplateIds.value = selectedTemplateIds.value.filter((x) => x !== id)
  } else {
    selectedTemplateIds.value = [...selectedTemplateIds.value, id]
  }
}

function toggleSelectAllVisibleTemplates() {
  const ids = modifiableVisibleTemplates.value.map((t) => t.id)
  if (ids.length === 0) return
  if (allModifiableVisibleSelected.value) {
    const set = new Set(ids)
    selectedTemplateIds.value = selectedTemplateIds.value.filter((id) => !set.has(id))
  } else {
    selectedTemplateIds.value = Array.from(new Set([...selectedTemplateIds.value, ...ids]))
  }
}

async function batchDeleteSelectedTemplates() {
  if (isManageMutationBusy.value) return
  const targets = visibleSelectedTemplates.value
  if (targets.length === 0) return
  const ok = await askConfirm({
    title: `批量删除 ${targets.length} 套话术模板`,
    message: `确定永久删除已勾选的 ${targets.length} 套话术模板？删除后无法恢复。`,
    confirmText: `确认删除 (${targets.length})`,
    danger: true,
  })
  if (!ok) return
  batchDeletingTemplates.value = true
  try {
    const ids = targets.map((t) => t.id)
    const res = await api.batchDeleteTemplates(ids)
    const delSet = new Set(ids)
    selectedTemplateIds.value = selectedTemplateIds.value.filter((id) => !delSet.has(id))
    await refreshTemplates()
    toast(`已批量删除 ${res.deleted} 套话术模板`, res.deleted > 0 ? 'success' : 'info')
  } catch (e: any) {
    toast(e.message || '批量删除话术模板失败', 'error')
  } finally {
    batchDeletingTemplates.value = false
  }
}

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
  editingTemplateId.value = null
  tplName.value = ''
  tplCategory.value = isSupport.value ? 'direct' : props.category
  tplContent.value = props.modelValue
  showSaveModal.value = true
  nextTick(() => tplNameInputRef.value?.focus())
}

function openEdit(tpl: MessageTemplate) {
  if (isManageMutationBusy.value) return
  editingTemplateId.value = tpl.id
  tplName.value = tpl.name
  tplCategory.value = isSupport.value ? 'direct' : tpl.category
  tplContent.value = tpl.content
  showManageModal.value = false
  showSaveModal.value = true
  nextTick(() => {
    tplNameInputRef.value?.focus()
    tplNameInputRef.value?.select()
  })
}

function openClone(tpl: MessageTemplate) {
  if (isManageMutationBusy.value) return
  editingTemplateId.value = null
  tplName.value = `${tpl.name} (副本)`
  tplCategory.value = isSupport.value ? 'direct' : tpl.category
  tplContent.value = tpl.content
  showManageModal.value = false
  showSaveModal.value = true
  nextTick(() => {
    tplNameInputRef.value?.focus()
    tplNameInputRef.value?.select()
  })
}

function openManageModal() {
  manageSearch.value = ''
  manageCategory.value = 'all_filter'
  selectedTemplateIds.value = []
  showManageModal.value = true
}

async function submitSave() {
  if (saving.value) return
  if (!tplName.value.trim()) return toast('请输入模板名称', 'error')
  if (!tplContent.value.trim()) return toast('请填写模板文案内容', 'error')
  saving.value = true
  try {
    await api.saveTemplate({
      id: editingTemplateId.value || undefined,
      name: tplName.value.trim(),
      category: isSupport.value ? 'direct' : tplCategory.value,
      content: tplContent.value,
    })
    await refreshTemplates()
    showSaveModal.value = false
    toast(editingTemplateId.value ? '话术模板已更新' : '话术模板已保存', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    saving.value = false
  }
}

function exportTemplatesJson() {
  if (store.templates.length === 0) return toast('暂无可导出的话术模板', 'info')
  const payload = store.templates.map((t) => ({
    name: t.name,
    category: t.category,
    content: t.content,
  }))
  const blob = new Blob([JSON.stringify(payload, null, 2) + '\n'], {
    type: 'application/json;charset=utf-8',
  })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = `tg-templates-${Date.now()}.json`
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1000)
  toast(`已导出 ${payload.length} 套话术模板 JSON`, 'success')
}

async function onImportTemplatesJson(e: Event) {
  const input = e.target as HTMLInputElement
  const file = input.files?.[0]
  if (!file || isManageMutationBusy.value) {
    input.value = ''
    return
  }
  if (file.size > 1024 * 1024) {
    toast('模板 JSON 文件请勿超过 1MB', 'error')
    input.value = ''
    return
  }
  importingTemplates.value = true
  let imported = 0
  try {
    const raw = await file.text()
    const parsed = JSON.parse(raw)
    if (!Array.isArray(parsed)) {
      throw new Error('JSON 根节点必须是模板数组 [{ name, category, content }]')
    }
    const truncatedCount = Math.max(0, parsed.length - 50)
    const items = parsed.slice(0, 50)
    let skipped = 0
    for (const row of items) {
      const name = String(row?.name ?? '').trim()
      const content = String(row?.content ?? '').trim()
      const rawCat = String(row?.category ?? 'all').trim()
      if (!name || !content) {
        skipped++
        continue
      }
      const category: 'all' | 'broadcast' | 'direct' = isSupport.value
        ? 'direct'
        : rawCat === 'broadcast' || rawCat === 'direct' || rawCat === 'all'
          ? rawCat
          : 'all'
      await api.saveTemplate({ name, category, content })
      imported++
    }
    await refreshTemplates()
    const suffixParts: string[] = []
    if (skipped > 0) suffixParts.push(`跳过无效 ${skipped} 条`)
    if (truncatedCount > 0) suffixParts.push(`单次最多导入 50 条，已忽略超出部分 ${truncatedCount} 条`)
    toast(
      `已导入 ${imported} 套话术模板${suffixParts.length > 0 ? `（${suffixParts.join('，')}）` : ''}`,
      imported > 0 ? 'success' : 'info',
    )
  } catch (err: any) {
    if (imported > 0) await refreshTemplates().catch(() => {})
    toast(err?.message || '导入模板 JSON 失败', 'error')
  } finally {
    importingTemplates.value = false
    input.value = ''
  }
}

async function removeTemplate(tpl: MessageTemplate) {
  if (isManageMutationBusy.value) return
  const ok = await askConfirm({
    title: '删除话术模板',
    message: `确定删除模板「${tpl.name}」？删除后无法恢复。`,
    confirmText: '确认删除',
    danger: true,
  })
  if (!ok) return
  deletingTemplateId.value = tpl.id
  try {
    await api.deleteTemplate(tpl.id)
    selectedTemplateIds.value = selectedTemplateIds.value.filter((id) => id !== tpl.id)
    await refreshTemplates()
    toast('模板已删除', 'success')
  } catch (e: any) {
    toast(e.message, 'error')
  } finally {
    deletingTemplateId.value = null
  }
}

async function runPreview() {
  if (previewing.value || !props.modelValue.trim()) return
  const seq = ++previewSeq
  const text = props.modelValue
  previewing.value = true
  try {
    const res = await api.previewSpintax(text, 3)
    if (seq === previewSeq) {
      previews.value = res.samples
    }
  } catch (e: any) {
    if (seq === previewSeq) {
      toast(e.message, 'error')
    }
  } finally {
    if (seq === previewSeq) {
      previewing.value = false
    }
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
          type="button"
          class="btn btn-xs"
          title="管理、编辑或批量导入导出话术模板 JSON"
          @click="openManageModal"
        >
          <BookOpen class="h-3 w-3" />
          管理 ({{ store.templates.length }})
        </button>
      </div>

      <div class="flex flex-wrap items-center gap-1.5">
        <button
          type="button"
          class="btn btn-ghost btn-xs !text-[var(--muted)]"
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
        <span class="font-medium text-[var(--ink-secondary)]">随机发送效果预览（每次发送独立抽取）</span>
        <button
          type="button"
          class="text-[var(--muted)] hover:text-[var(--ink)]"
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
        <span class="mr-1.5 text-[11px] font-semibold text-[var(--accent)]">#{{ idx + 1 }}</span>{{ sample }}
      </div>
    </div>

    <!-- Save / Edit Template Modal -->
    <Teleport to="body">
      <div
        v-if="showSaveModal"
        class="modal-backdrop !z-[60]"
        role="dialog"
        aria-modal="true"
        @click.self="!saving && (showSaveModal = false)"
      >
      <div class="modal-panel w-full max-w-md p-6">
        <h3 class="text-[15px] font-semibold text-[var(--ink)]">
          {{ editingTemplateId ? '编辑话术模板' : '保存为话术模板' }}
        </h3>
        <p class="mt-1 text-xs text-[var(--muted)]">
          {{ editingTemplateId ? '修改后将即时同步至全部群发与私信模板选择器。' : '保存到本地数据库后，可在群发与私信页面随时一键套用。' }}
        </p>
        <div class="mt-4 space-y-3">
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">模板名称</label>
            <input ref="tplNameInputRef" v-model="tplName" maxlength="120" class="input" placeholder="例如：新品推广开场白" @keydown.enter="(e) => { if (!e.isComposing && e.keyCode !== 229) { e.preventDefault(); submitSave() } }" />
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">适用范围</label>
            <div class="segmented">
              <button
                v-if="!isSupport"
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'all' }"
                :disabled="saving"
                @click="tplCategory = 'all'"
              >
                通用
              </button>
              <button
                v-if="!isSupport"
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'broadcast' }"
                :disabled="saving"
                @click="tplCategory = 'broadcast'"
              >
                仅群发
              </button>
              <button
                type="button"
                class="segmented-btn"
                :class="{ 'segmented-btn-active': tplCategory === 'direct' }"
                :disabled="saving"
                @click="tplCategory = 'direct'"
              >
                仅私信
              </button>
            </div>
          </div>
          <div>
            <label class="mb-1.5 block text-xs font-medium text-[var(--ink-secondary)]">模板文案内容</label>
            <textarea
              v-model="tplContent"
              rows="4"
              maxlength="8192"
              class="textarea text-xs"
              placeholder="支持 {你好|您好} Spintax 随机词与 {{rand4}} 随机后缀"
            ></textarea>
          </div>
        </div>
        <div class="mt-5 flex justify-end gap-2">
          <button type="button" class="btn btn-sm" :disabled="saving" @click="showSaveModal = false">取消</button>
          <button type="button" class="btn btn-primary btn-sm" :disabled="saving" @click="submitSave">
            {{ saving ? '保存中…' : editingTemplateId ? '保存修改' : '保存模板' }}
          </button>
        </div>
      </div>
      </div>
    </Teleport>

    <!-- Manage Templates Modal -->
    <Teleport to="body">
      <div
        v-if="showManageModal"
        class="modal-backdrop !z-[60]"
        role="dialog"
        aria-modal="true"
        @click.self="!importingTemplates && !batchDeletingTemplates && !deletingTemplateId && (showManageModal = false)"
      >
      <div class="modal-panel flex max-h-[80dvh] w-full max-w-lg flex-col overflow-hidden">
        <div class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] px-5 py-4">
          <h3 class="text-[15px] font-semibold text-[var(--ink)]">管理已存话术模板</h3>
          <div class="flex items-center gap-1.5">
            <input
              ref="tplImportInput"
              type="file"
              accept=".json,application/json"
              class="hidden"
              @change="onImportTemplatesJson"
            />
            <button
              type="button"
              class="btn btn-xs"
              :disabled="isManageMutationBusy"
              title="从团队共享的模板 JSON 文件批量导入"
              @click="tplImportInput?.click()"
            >
              <Upload class="h-3 w-3" />
              {{ importingTemplates ? '导入中…' : '导入 JSON' }}
            </button>
            <button
              v-if="store.templates.length > 0"
              type="button"
              class="btn btn-xs"
              title="将全部话术模板导出为 JSON 便于跨实例迁移或团队共享"
              @click="exportTemplatesJson"
            >
              <Download class="h-3 w-3" />
              导出 JSON
            </button>
            <button
              type="button"
              class="btn btn-xs"
              :disabled="importingTemplates || batchDeletingTemplates || Boolean(deletingTemplateId)"
              @click="showManageModal = false"
            >
              关闭
            </button>
          </div>
        </div>
        <div
          v-if="store.templates.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface-alt)] px-5 py-2.5 text-xs"
        >
          <div class="flex flex-wrap items-center gap-1 rounded-[6px] bg-[var(--surface)] p-0.5">
            <button
              v-for="tab in [
                { k: 'all_filter', l: `全部 (${store.templates.length})` },
                { k: 'all', l: '通用' },
                { k: 'broadcast', l: '群发' },
                { k: 'direct', l: '私信' },
              ]"
              :key="tab.k"
              type="button"
              class="cursor-pointer rounded-[4px] px-2 py-0.5 text-[11px] font-medium transition-colors"
              :class="
                manageCategory === tab.k
                  ? 'bg-[var(--ink-field)] text-[var(--ink-field-text)]'
                  : 'text-[var(--muted)] hover:text-[var(--ink)]'
              "
              @click="manageCategory = tab.k as any"
            >
              {{ tab.l }}
            </button>
          </div>
          <div class="relative min-w-[160px] flex-1 max-w-[240px]">
            <Search class="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-[var(--muted)]" />
            <input
              v-model="manageSearch"
              class="input !h-7 !bg-[var(--surface)] !pl-7 !pr-7 !text-xs"
              placeholder="搜索模板名或文案…"
            />
            <button
              v-if="manageSearch"
              type="button"
              class="absolute right-1.5 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--muted)] hover:text-[var(--ink)]"
              title="清除搜索词"
              @click="manageSearch = ''"
            >
              <X class="h-3 w-3" />
            </button>
          </div>
        </div>
        <div
          v-if="modifiableVisibleTemplates.length > 0"
          class="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--line-subtle)] bg-[var(--surface)] px-5 py-1.5 text-xs"
        >
          <label class="flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-[var(--ink)]">
            <input
              type="checkbox"
              :checked="allModifiableVisibleSelected"
              @change="toggleSelectAllVisibleTemplates"
            />
            <span>
              {{
                visibleSelectedTemplates.length > 0
                  ? `已勾选 ${visibleSelectedTemplates.length} / ${modifiableVisibleTemplates.length} 套`
                  : `全选可删模板 (${modifiableVisibleTemplates.length})`
              }}
            </span>
          </label>
          <div v-if="visibleSelectedTemplates.length > 0" class="flex items-center gap-1.5">
            <button
              type="button"
              class="btn btn-danger btn-xs"
              :disabled="isManageMutationBusy"
              @click="batchDeleteSelectedTemplates"
            >
              <Trash2 class="h-3 w-3" />
              {{ batchDeletingTemplates ? '删除中…' : `批量删除 (${visibleSelectedTemplates.length})` }}
            </button>
            <button
              type="button"
              class="btn btn-ghost btn-xs"
              :disabled="isManageMutationBusy"
              @click="selectedTemplateIds = []"
            >
              取消勾选
            </button>
          </div>
        </div>
        <div class="flex-1 divide-y divide-[var(--line-subtle)] overflow-y-auto px-5">
          <div v-if="store.templates.length === 0" class="py-10 text-center text-xs text-[var(--muted)]">
            暂无已保存的模板
          </div>
          <div v-else-if="filteredManageTemplates.length === 0" class="py-10 text-center text-xs text-[var(--muted)]">
            当前筛选条件下没有匹配的话术模板
          </div>
          <div v-for="t in filteredManageTemplates" :key="t.id" class="flex items-start justify-between gap-3 py-3">
            <div class="flex min-w-0 flex-1 items-start gap-2.5">
              <input
                v-if="canModifyTemplate(t)"
                type="checkbox"
                class="mt-1 shrink-0"
                :checked="selectedTplIdSet.has(t.id)"
                @change="toggleSelectTemplate(t.id)"
              />
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-2">
                  <span class="font-medium text-[var(--ink)]">{{ t.name }}</span>
                  <span class="badge badge-gray">
                    {{ t.category === 'broadcast' ? '群发' : t.category === 'direct' ? '私信' : '通用' }}
                  </span>
                </div>
                <p class="mt-1 line-clamp-2 whitespace-pre-wrap text-xs text-[var(--muted)]">{{ t.content }}</p>
              </div>
            </div>
            <div class="flex shrink-0 items-center gap-1.5">
              <button
                type="button"
                class="btn btn-primary btn-xs"
                :disabled="importingTemplates || batchDeletingTemplates || Boolean(deletingTemplateId)"
                @click="
                  () => {
                    emit('update:modelValue', t.content)
                    previews = []
                    showManageModal = false
                    toast(`已套用「${t.name}」`, 'info')
                  }
                "
              >
                套用
              </button>
              <button
                type="button"
                class="btn btn-xs"
                :disabled="isManageMutationBusy"
                title="克隆为新模板用于 A/B 文案变体"
                @click="openClone(t)"
              >
                <Copy class="h-3 w-3" />
              </button>
              <button
                v-if="canModifyTemplate(t)"
                type="button"
                class="btn btn-xs"
                :disabled="isManageMutationBusy"
                title="编辑模板名称、分类或文案"
                @click="openEdit(t)"
              >
                <Pencil class="h-3 w-3" />
              </button>
              <button
                v-if="canModifyTemplate(t)"
                type="button"
                class="btn btn-danger btn-xs"
                :disabled="isManageMutationBusy"
                title="删除模板"
                @click="removeTemplate(t)"
              >
                <Trash2 class="h-3 w-3" />
              </button>
            </div>
          </div>
        </div>
      </div>
      </div>
    </Teleport>
  </div>
</template>
