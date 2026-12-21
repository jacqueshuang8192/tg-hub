/**
 * 会话级未发送草稿响应式缓存（`sessionStorage` 持久化，最多保留 60 个最近会话）。
 *
 * 解决客服在全号聚合收件箱中频繁切换客户对话时，未发出的长报价/跟进话术意外丢失的痛点，
 * 并同步向左侧会话列表输出实时 `[草稿]` 标识。
 */
import { reactive } from 'vue'

const STORAGE_KEY = 'tg_chat_drafts_v1'
const MAX_DRAFTS = 60

interface DraftStore {
  entries: Record<string, string>
}

function loadInitial(): Record<string, string> {
  try {
    const raw = sessionStorage.getItem(STORAGE_KEY)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      const clean: Record<string, string> = {}
      for (const [k, v] of Object.entries(parsed)) {
        if (typeof v === 'string' && v.trim()) {
          clean[k] = v.slice(0, 4096)
        }
      }
      return clean
    }
  } catch {
    // ignore storage errors
  }
  return {}
}

const state = reactive<DraftStore>({
  entries: loadInitial(),
})

function persist() {
  try {
    sessionStorage.setItem(STORAGE_KEY, JSON.stringify(state.entries))
  } catch {
    // ignore quota errors
  }
}

export function chatDraftKey(accountId: string, dialogId: number): string {
  return `${accountId}:${dialogId}`
}

export function getChatDraft(accountId: string, dialogId: number): string {
  if (!accountId || !dialogId) return ''
  return state.entries[chatDraftKey(accountId, dialogId)] || ''
}

export function setChatDraft(accountId: string, dialogId: number, text: string) {
  if (!accountId || !dialogId) return
  const key = chatDraftKey(accountId, dialogId)
  if (!text.trim()) {
    if (key in state.entries) {
      delete state.entries[key]
      persist()
    }
    return
  }
  // 刷新键顺序并在超限时淘汰最早草稿
  if (key in state.entries) {
    delete state.entries[key]
  }
  state.entries[key] = text.slice(0, 4096)
  const keys = Object.keys(state.entries)
  if (keys.length > MAX_DRAFTS) {
    for (const oldKey of keys.slice(0, keys.length - MAX_DRAFTS)) {
      delete state.entries[oldKey]
    }
  }
  persist()
}

export function clearChatDraft(accountId: string, dialogId: number) {
  if (!accountId || !dialogId) return
  const key = chatDraftKey(accountId, dialogId)
  if (key in state.entries) {
    delete state.entries[key]
    persist()
  }
}

/** 退出登录或会话失效时清空全部内存与 sessionStorage 私聊草稿，防止共用浏览器切换低权限子账号时泄露客户对话草稿。 */
export function clearAllChatDrafts() {
  for (const key of Object.keys(state.entries)) {
    delete state.entries[key]
  }
  try {
    sessionStorage.removeItem(STORAGE_KEY)
  } catch {
    // ignore storage errors
  }
}
