// Пункты меню страницы → описание для родного меню ядра. Отдельно от Tauri, чтобы проверять тестами.
// items: [{ label, run, danger?, disabled?, icon?, separator? }]; translate(label) → текст на языке интерфейса.
// icon — имя символического значка темы (например, starred-symbolic), а не путь к файлу.
export function toNative(items, translate) {
  const runs = [];
  const native = items.map((item) => {
    if (item.separator) return { id: null, separator: true };
    runs.push(item.run);
    const entry = { id: runs.length - 1, label: translate(item.label), danger: !!item.danger, disabled: !!item.disabled };
    if (item.icon) entry.icon = item.icon;
    return entry;
  });
  return { native, runs };
}
