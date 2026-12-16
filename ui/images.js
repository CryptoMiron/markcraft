/// Можно ли грузить картинку по этому адресу. Редактор локальный и в сеть
/// не ходит (SPEC I4): пропускаем только пути без схемы и `file:`,
/// а `http:`, `https:`, `//host`, `data:` и прочее — плейсхолдером.
export function imageAllowed(src) {
  if (/^\/\//.test(src)) return false
  const scheme = /^([a-z][a-z0-9+.-]*):/i.exec(src)
  return !scheme || scheme[1].toLowerCase() === 'file'
}
