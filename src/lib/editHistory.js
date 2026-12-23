// WebKitGTK не назначает Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y на отмену и повтор правки,
// хотя стек отмены в движке есть и document.execCommand с ним работает. Обработчик
// возвращает привычные сочетания текстовым полям всех окон приложения.
// Логическая клавиша важнее физической: на AZERTY/QWERTZ Ctrl+Z — это та же буква Z,
// а на кириллице event.key не латинский, поэтому там смотрим на позицию клавиши.

const TEXT_INPUT_TYPES = new Set(['text', 'search', 'email', 'url', 'tel', 'password', 'number']);

export function editHistoryCommand(event) {
  if (!event || event.defaultPrevented || event.isComposing) return null;
  const mod = event.ctrlKey || event.metaKey;
  if (!mod || event.altKey) return null;
  const key = typeof event.key === 'string' ? event.key.toLowerCase() : '';
  const shift = !!event.shiftKey;
  if (key === 'z') return shift ? 'redo' : 'undo';
  if (key === 'y' && !shift) return 'redo';
  // Не-ASCII буква (кириллица) или неопознанная клавиша: ориентируемся на физическую.
  const asciiPrintable = key.length === 1 && key.charCodeAt(0) < 128;
  if (!asciiPrintable) {
    if (event.code === 'KeyZ') return shift ? 'redo' : 'undo';
    if (event.code === 'KeyY' && !shift) return 'redo';
  }
  return null;
}

export function isEditableTarget(target) {
  if (!target || typeof target !== 'object') return false;
  const el = target.nodeType === 3 ? target.parentElement : target;
  if (!el || el.nodeType !== 1) return false;
  const tag = typeof el.tagName === 'string' ? el.tagName.toLowerCase() : '';
  if (tag === 'textarea') return !el.disabled && !el.readOnly;
  if (tag === 'input') {
    const type = typeof el.type === 'string' && el.type ? el.type.toLowerCase() : 'text';
    return TEXT_INPUT_TYPES.has(type) && !el.disabled && !el.readOnly;
  }
  return el.isContentEditable === true;
}

function eventTarget(event) {
  if (typeof event.composedPath === 'function') {
    const first = event.composedPath()[0];
    if (first) return first;
  }
  return event.target;
}

export function installEditHistory({ win = globalThis.window, doc = globalThis.document } = {}) {
  if (!win || !doc || typeof doc.execCommand !== 'function') return () => {};
  const handler = (event) => {
    const command = editHistoryCommand(event);
    if (!command || !isEditableTarget(eventTarget(event))) return;
    if (doc.execCommand(command, false, null)) event.preventDefault();
  };
  win.addEventListener('keydown', handler);
  return () => win.removeEventListener('keydown', handler);
}
