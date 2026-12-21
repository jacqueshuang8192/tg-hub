/**
 * 基于 `sessionStorage` 的表单草稿暂存工具。
 *
 * 用于群发、单发/监控与加群等长表单页面：用户在当前浏览器标签页内切换菜单时自动保留未提交的草稿，
 * 提交成功或点击清空时通过 `runWithoutSave` 屏蔽一次写回监听并移除存储键。
 */

/** 从 `sessionStorage` 安全读取草稿 JSON 对象（无缓存、解析异常或非纯对象时返回空对象）。 */
export function readSessionDraft(key: string): Record<string, any> {
  try {
    const raw = sessionStorage.getItem(key)
    if (!raw) return {}
    const parsed = JSON.parse(raw)
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : {}
  } catch {
    return {}
  }
}

/** 将草稿数据安全写入 `sessionStorage`（静默忽略隐私模式或配额超限异常）。 */
export function writeSessionDraft(key: string, payload: Record<string, any>) {
  try {
    sessionStorage.setItem(key, JSON.stringify(payload))
  } catch {
    // 忽略浏览器隐私模式或容量受限错误
  }
}

/** 移除指定键对应的草稿缓存。 */
export function removeSessionDraft(key: string) {
  try {
    sessionStorage.removeItem(key)
  } catch {
    // 忽略存储访问异常
  }
}

/** 退出登录或切换账号时清空当前标签页内全部业务表单草稿（`tg_panel_draft_*`），防止跨用户残留目标名单与文案。 */
export function clearAllSessionDrafts() {
  try {
    const toRemove: string[] = []
    for (let i = 0; i < sessionStorage.length; i++) {
      const k = sessionStorage.key(i)
      if (k && k.startsWith('tg_panel_draft_')) {
        toRemove.push(k)
      }
    }
    for (const k of toRemove) {
      sessionStorage.removeItem(k)
    }
  } catch {
    // 忽略存储访问异常
  }
}

/**
 * 创建带「写回抑制开关」的草稿控制器，避免代码主动重置表单字段时重新触发 `watch` 写入空草稿。
 * 采用引用计数 + `try/finally` 防重入与防异常永久锁死。
 */
export function createDraftController() {
  let suppressedCount = 0
  return {
    /** 当前是否处于静默重置期。 */
    isSuppressed: () => suppressedCount > 0,
    /** 在静默期内执行重置回调（下一事件循环自动释放计数）。 */
    runSilently(fn: () => void) {
      suppressedCount += 1
      try {
        fn()
      } finally {
        setTimeout(() => {
          suppressedCount = Math.max(0, suppressedCount - 1)
        }, 0)
      }
    },
  }
}
