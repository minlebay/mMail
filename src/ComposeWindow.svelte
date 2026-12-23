<script>
  import { t } from './lib/i18n.js';
  import { onMount, tick } from 'svelte';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { listen } from '@tauri-apps/api/event';
  import TitleBar from './lib/TitleBar.svelte';
  import Icon from './lib/Icon.svelte';
  import Select from './lib/Select.svelte';
  import { applyTheme, isDark } from './lib/themes.js';
  import { formatHtml } from './lib/htmlFormat.js';
  import { composeInit, sendMessage, pickAttachments, getAppearance, cleanComposeHtml, saveDraft, deleteDraft } from './lib/api.js';

  const win = getCurrentWindow();

  let init = $state(null);
  let error = $state('');
  let from = $state('');
  let to = $state('');
  let cc = $state('');
  let bcc = $state('');
  let showCc = $state(false);
  let subject = $state('');
  let mode = $state('html');
  let text = $state('');
  // Режим «Код»: HTML письма как текст с тегами.
  let code = $state('');
  // HTML и текст на момент перехода в «Текст»: если текст не меняли, возвращаем исходную
  // разметку с цитатой, а не собранную заново из plain text.
  let htmlBeforeText = null;
  let textBeforeHtml = null;
  let textCameFromCode = false;
  // Снимок для «Кода»: если код не правили, возвращаем исходную разметку без
  // переформатирования — иначе добавленные отступы сдвигали бы курсор.
  let htmlBeforeCode = null;
  let codeBeforeHtml = null;
  let htmlBeforeCodeSafe = false;
  // Курсор в HTML-редакторе: числовой offset переживает замену innerHTML по возвращении
  // из «Текста» или «Кода». Узлы старого Range после перерисовки уже не существуют.
  let htmlCaret = null;
  let linkAnchor = null;
  let linkRemovable = $state(false);
  let editor = $state();
  let attachments = $state([]);
  let sending = $state(false);
  let confirmDiscard = $state(false);
  let maximized = $state(false);
  let middleClickMinimize = $state(true);
  let linkOpen = $state(false);
  let linkUrl = $state('');
  let savedRange = null;
  let touched = $state(false);
  let draftId = $state(null);
  // '' — ещё не сохраняли, saving / saved / error.
  let draftStatus = $state('');
  let draftError = $state('');
  let draftTimer = null;
  let savingPromise = null;
  let savePending = false;
  let draftDirty = false;
  let closing = false;
  let sent = false;

  // Оформление как у главного окна, и сразу подхватываем изменения из настроек.
  function applyAppearance(a) {
    applyTheme(a.theme, a.opacity ?? undefined, isDark(a), a.blurEnabled ?? true);
    middleClickMinimize = a.middleClickMinimize;
  }

  onMount(() => {
    getAppearance().then(applyAppearance);
    const stop = listen('appearance-changed', (e) => applyAppearance(e.payload));
    const syncMaximized = () => win.isMaximized().then((m) => (maximized = m));
    syncMaximized();
    window.addEventListener('resize', syncMaximized);
    document.addEventListener('selectionchange', rememberSelection);

    composeInit()
      .then((data) => {
        init = data;
        from = data.from;
        to = data.to;
        cc = data.cc ?? '';
        bcc = data.bcc ?? '';
        showCc = !!(cc || bcc);
        subject = data.subject;
        attachments = data.attachments ?? [];
        draftId = data.draftId ?? null;
        if (draftId != null) draftStatus = 'saved';
        setupBody(data);
      })
      .catch((e) => (error = String(e)));

    return () => {
      stop.then((f) => f());
      window.removeEventListener('resize', syncMaximized);
      document.removeEventListener('selectionchange', rememberSelection);
    };
  });

  $effect(() => {
    win.setTitle(subject.trim() || $t("Новое письмо"));
  });

  const escapeHtml = (s) => s.replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);

  // HTML → текст с переносами строк на месте блоков (DOMParser не исполняет скрипты и не грузит картинки).
  function htmlToText(html) {
    const doc = new DOMParser().parseFromString(html, 'text/html');
    const BLOCK = /^(P|DIV|LI|TR|H[1-6]|BLOCKQUOTE|PRE|TABLE|UL|OL)$/;
    let out = '';
    const walk = (node) => {
      if (node.nodeType === Node.TEXT_NODE) {
        out += node.textContent.replace(/\s+/g, ' ');
        return;
      }
      if (node.nodeName === 'BR') {
        out += '\n';
        return;
      }
      const block = BLOCK.test(node.nodeName);
      if (block && out && !out.endsWith('\n')) out += '\n';
      node.childNodes.forEach(walk);
      if (block && !out.endsWith('\n')) out += '\n';
    };
    walk(doc.body);
    return out.replace(/\n{3,}/g, '\n\n').trim();
  }

  const textToHtml = (t) =>
    t
      .split('\n')
      .map((line) => `<div>${line ? escapeHtml(line) : '<br>'}</div>`)
      .join('');

  function setupBody(data) {
    if (data.draftId != null) {
      if (data.draftMode === 'text') {
        mode = 'text';
        text = data.body ?? '';
        editor.innerHTML = text ? textToHtml(text) : '<div><br></div>';
        htmlBeforeText = editor.innerHTML;
        textBeforeHtml = text;
        touched = false;
        return;
      }
      editor.innerHTML = data.draftHtml ?? (data.body ? textToHtml(data.body) : '<div><br></div>');
      touched = false;
      placeCaretAtEnd();
      return;
    }
    if (!data.quoteHtml && !data.quoteHeader) {
      // Готовый текст (письмо открыто извне) — закрытие окна переспросит, как после правки.
      editor.innerHTML = data.body ? textToHtml(data.body) : '<div><br></div>';
      if (data.body) touched = true;
      return;
    }
    const header = escapeHtml(data.quoteHeader ?? '').replace(/\n/g, '<br>');
    const quote = data.quoteHtml ?? '';
    // Текст из CLI (`reply ID --body …`) — над цитатой; без него остаются пустые строки.
    const intro = data.body
      ? `${textToHtml(data.body)}<div><br></div>`
      : '<div><br></div><div><br></div>';
    editor.innerHTML =
      data.kind === 'forward'
        ? `${intro}<div class="fwd">${header}</div>${quote}`
        : `${intro}<div>${header}</div><blockquote type="cite">${quote}</blockquote>`;
    if (data.body) touched = true;
    placeCaretAtStart();
  }

  function placeCaretAtStart() {
    editor.focus();
    const range = document.createRange();
    range.setStart(editor, 0);
    range.collapse(true);
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }

  function placeCaretAtEnd() {
    editor.focus();
    const range = document.createRange();
    range.selectNodeContents(editor);
    range.collapse(false);
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }

  function editorOffset(node, offset) {
    const range = document.createRange();
    range.selectNodeContents(editor);
    range.setEnd(node, offset);
    return range.toString().length;
  }

  // Запомнить курсор/выделение перед уходом из HTML-режима. Клик по кнопке режима
  // иногда успевает увести выделение из редактора — тогда берём последнее известное.
  function captureEditorCaret() {
    const sel = window.getSelection();
    const current = sel?.rangeCount ? sel.getRangeAt(0) : null;
    const range =
      current && editor?.contains(current.commonAncestorContainer)
        ? current
        : savedRange && editor?.contains(savedRange.commonAncestorContainer)
          ? savedRange
          : null;
    if (!editor || !range) return null;
    return {
      start: editorOffset(range.startContainer, range.startOffset),
      end: range.collapsed ? null : editorOffset(range.endContainer, range.endOffset),
    };
  }

  function pointAtOffset(offset) {
    const walker = document.createTreeWalker(editor, NodeFilter.SHOW_TEXT);
    let seen = 0;
    let last = null;
    while (walker.nextNode()) {
      const node = walker.currentNode;
      const length = node.nodeValue.length;
      if (offset <= seen + length) return { node, offset: Math.max(0, offset - seen) };
      seen += length;
      last = node;
    }
    return last ? { node: last, offset: last.nodeValue.length } : null;
  }

  function restoreEditorCaret(point) {
    if (!editor) return;
    editor.focus({ preventScroll: true });
    if (!point) return;
    const start = pointAtOffset(point.start);
    if (!start) {
      // Пустой редактор: единственный возможный курсор — в начале.
      const range = document.createRange();
      range.selectNodeContents(editor);
      range.collapse(true);
      const sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
      return;
    }
    const end = point.end == null ? start : pointAtOffset(point.end) ?? start;
    const range = document.createRange();
    range.setStart(start.node, start.offset);
    range.setEnd(end.node, end.offset);
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }

  // HTML из буфера или чужой страницы проходит через санитайзер ядра: убираем <style>,
  // обработчики и внешние картинки, которые WebKit мог бы сохранить при вставке. Обычный
  // текст не трогаем — его вставляет сам браузер.
  function currentRange() {
    const sel = window.getSelection();
    return sel?.rangeCount ? sel.getRangeAt(0).cloneRange() : null;
  }

  async function insertSanitized(html, plain) {
    const range = currentRange();
    try {
      const clean = await cleanComposeHtml(html);
      editor.focus();
      if (range && editor.contains(range.commonAncestorContainer)) {
        const sel = window.getSelection();
        sel.removeAllRanges();
        sel.addRange(range);
      }
      if (!clean && plain) {
        document.execCommand('insertText', false, plain);
      } else {
        document.execCommand('insertHTML', false, clean);
      }
      markChanged();
    } catch (e) {
      if (plain) {
        editor.focus();
        document.execCommand('insertText', false, plain);
        markChanged();
      } else {
        error = String(e);
      }
    }
  }

  function onPaste(event) {
    const html = event.clipboardData?.getData('text/html');
    if (!html) return; // обычная вставка текста — браузер сделает сам
    event.preventDefault();
    insertSanitized(html, event.clipboardData.getData('text/plain'));
  }

  function onDrop(event) {
    const html = event.dataTransfer?.getData('text/html');
    if (!html) return; // файлы и текст — поведение по умолчанию
    event.preventDefault();
    insertSanitized(html, event.dataTransfer.getData('text/plain'));
  }

  const currentHtml = () => (mode === 'html' ? editor.innerHTML : mode === 'code' ? code : textToHtml(text));

  async function switchMode(next) {
    if (next === mode) return;
    if (mode === 'html') htmlCaret = captureEditorCaret();
    if (next === 'text') {
      htmlBeforeText = currentHtml();
      textCameFromCode = mode === 'code';
      text = htmlToText(htmlBeforeText);
      textBeforeHtml = text;
      mode = next;
      return;
    }
    if (next === 'code') {
      const unchangedText = mode === 'text' && text === textBeforeHtml && htmlBeforeText !== null;
      htmlBeforeCode = unchangedText ? htmlBeforeText : currentHtml();
      htmlBeforeCodeSafe = !(unchangedText && textCameFromCode);
      code = formatHtml(htmlBeforeCode);
      codeBeforeHtml = code;
      mode = next;
      return;
    }
    // Возвращаемся в HTML. Если текст или код не меняли — восстанавливаем прежнюю
    // разметку целиком, иначе форматирование цитаты терялось бы при каждом переключении.
    const unchangedText = mode === 'text' && text === textBeforeHtml && htmlBeforeText !== null;
    const unchangedCode = mode === 'code' && code === codeBeforeHtml && htmlBeforeCode !== null;
    let clean = unchangedCode ? htmlBeforeCode : unchangedText ? htmlBeforeText : currentHtml();
    // HTML из «Кода» (и сохранённый там снимок) пропускаем через фильтр ядра;
    // текст экранирован textToHtml и безопасен.
    if ((mode === 'code' && !unchangedCode) || (unchangedCode && !htmlBeforeCodeSafe) || (unchangedText && textCameFromCode)) {
      try {
        clean = await cleanComposeHtml(clean);
      } catch (e) {
        error = String(e);
        return;
      }
    }
    const caret = htmlCaret;
    mode = next;
    // Сначала Svelte убирает display:none у редактора, иначе focus() не сработает.
    await tick();
    if (mode !== next) return;
    const same = editor.innerHTML === clean;
    if (!same) editor.innerHTML = clean;
    // Если разметка не менялась, старый Range ещё указывает на живые узлы — он точнее
    // числового offset (например, курсор в пустой строке).
    if (same && savedRange && editor.contains(savedRange.commonAncestorContainer)) {
      editor.focus({ preventScroll: true });
      const sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(savedRange);
    } else if (caret) {
      restoreEditorCaret(caret);
    }
  }

  // Панель форматирования: execCommand работает с выделением внутри contenteditable.
  function format(command, value = null) {
    editor.focus();
    document.execCommand(command, false, value);
    markChanged();
  }

  // Последнее положение курсора/выделения в теле письма: поле адреса ссылки забирает фокус,
  // а сам редактор при focus() ставит курсор в начало.
  function rememberSelection() {
    const sel = window.getSelection();
    if (sel.rangeCount && editor?.contains(sel.getRangeAt(0).commonAncestorContainer)) {
      savedRange = sel.getRangeAt(0).cloneRange();
    }
  }

  // Ссылка под курсором или внутри выделения — её можно изменить или убрать.
  function linkAt(range) {
    if (!range) return null;
    const node = range.commonAncestorContainer;
    const el = node.nodeType === Node.ELEMENT_NODE ? node : node.parentElement;
    const anchor = el?.closest('a');
    if (anchor && editor.contains(anchor)) return anchor;
    return range.collapsed ? null : [...editor.querySelectorAll('a')].find((a) => range.intersectsNode(a)) ?? null;
  }

  function openLink() {
    rememberSelection();
    linkAnchor = linkAt(savedRange);
    linkRemovable = !!linkAnchor;
    linkUrl = linkAnchor?.getAttribute('href') ?? 'https://';
    linkOpen = true;
  }

  function restoreSelection() {
    editor.focus();
    const sel = window.getSelection();
    sel.removeAllRanges();
    if (savedRange && editor.contains(savedRange.commonAncestorContainer)) {
      sel.addRange(savedRange);
    } else {
      // Курсор в тело ещё не ставили — в конец письма.
      const end = document.createRange();
      end.selectNodeContents(editor);
      end.collapse(false);
      sel.addRange(end);
    }
    return sel;
  }

  function removeLink() {
    linkOpen = false;
    const sel = restoreSelection();
    // Курсор просто стоит в ссылке — убираем её целиком, текст остаётся.
    if (sel.isCollapsed && linkAnchor) {
      const range = document.createRange();
      range.selectNodeContents(linkAnchor);
      sel.removeAllRanges();
      sel.addRange(range);
    }
    document.execCommand('unlink');
    markChanged();
  }

  function applyLink(e) {
    e.preventDefault();
    const url = linkUrl.trim();
    linkOpen = false;
    if (!/^(https?:\/\/|mailto:)\S+$/i.test(url)) return;
    const sel = restoreSelection();
    if (sel.isCollapsed && linkAnchor) {
      // Курсор в существующей ссылке — меняем её адрес.
      linkAnchor.setAttribute('href', url);
    } else if (sel.isCollapsed) {
      // Без выделения — вставляем сам адрес ссылкой там, где курсор.
      document.execCommand('insertHTML', false, `<a href="${escapeHtml(url)}">${escapeHtml(url)}</a>`);
    } else {
      document.execCommand('createLink', false, url);
    }
    markChanged();
  }

  async function attach() {
    const picked = await pickAttachments();
    if (!picked.length) return;
    attachments = [...attachments, ...picked];
    markChanged();
  }

  const size = (bytes) =>
    bytes < 1024 ? `${bytes} ${$t("Б")}` : bytes < 1048576 ? `${(bytes / 1024).toFixed(0)} ${$t("КБ")}` : `${(bytes / 1048576).toFixed(1)} ${$t("МБ")}`;
  const totalSize = $derived(attachments.reduce((sum, a) => sum + a.size, 0));

  function bodyHasContent() {
    if (mode === 'text') return text.trim().length > 0;
    if (mode === 'code') return code.trim().length > 0;
    const html = editor?.innerHTML ?? '';
    return (editor?.innerText ?? '').trim().length > 0 || /<(img|table|hr|video|audio)\b/i.test(html);
  }

  function hasDraftContent() {
    return draftId != null || !!to.trim() || !!cc.trim() || !!bcc.trim() || !!subject.trim() || attachments.length > 0 || bodyHasContent();
  }

  function draftSnapshot() {
    const body = mode === 'html' ? editor.innerText : mode === 'code' ? htmlToText(code) : text;
    return {
      id: draftId,
      from: from || '',
      to,
      cc,
      bcc,
      subject,
      body,
      html: mode === 'text' ? null : currentHtml(),
      mode: mode === 'text' ? 'text' : 'html',
      inReplyTo: init?.inReplyTo ?? null,
      references: init?.references ?? [],
      attachments: attachments.map((a) => a.id),
    };
  }

  function markChanged() {
    touched = true;
    if (!init || sent || closing) return;
    draftDirty = true;
    draftError = '';
    draftStatus = 'saving';
    clearTimeout(draftTimer);
    draftTimer = setTimeout(() => {
      draftTimer = null;
      saveDraftNow();
    }, 1000);
  }

  async function deliverDraftSave() {
    if (sent) return;
    if (draftId == null && !hasDraftContent()) {
      draftStatus = '';
      return;
    }
    draftStatus = 'saving';
    draftError = '';
    const payload = draftSnapshot();
    draftDirty = false;
    try {
      const saved = await saveDraft(payload);
      draftId = saved.id;
      draftStatus = 'saved';
    } catch (e) {
      draftDirty = true;
      draftStatus = 'error';
      draftError = String(e);
    }
  }

  function saveDraftNow() {
    clearTimeout(draftTimer);
    draftTimer = null;
    if (sent) return Promise.resolve();
    if (draftId == null && !hasDraftContent()) {
      draftStatus = '';
      return Promise.resolve();
    }
    if (savingPromise) {
      savePending = true;
      return savingPromise;
    }
    savingPromise = (async () => {
      do {
        savePending = false;
        await deliverDraftSave();
      } while (savePending && !sent);
      savingPromise = null;
    })();
    return savingPromise;
  }

  async function flushDraftSave() {
    clearTimeout(draftTimer);
    draftTimer = null;
    if (savingPromise) await savingPromise;
    if (draftDirty && !sent) await saveDraftNow();
    if (savingPromise) await savingPromise;
  }

  async function send() {
    if (sending || !init) return;
    sending = true;
    error = '';
    clearTimeout(draftTimer);
    draftTimer = null;
    try {
      await flushDraftSave();
      const html = mode === 'text' ? null : currentHtml();
      sent = true;
      await sendMessage({
        from,
        to,
        cc,
        bcc,
        subject,
        body: mode === 'html' ? editor.innerText : mode === 'code' ? htmlToText(code) : text,
        html,
        attachments: attachments.map((a) => a.id),
        inReplyTo: init.inReplyTo,
        references: init.references,
        draftId: draftId ?? null,
      });
      draftId = null;
      draftDirty = false;
      await win.close();
    } catch (e) {
      sent = false;
      error = String(e);
    } finally {
      sending = false;
    }
  }

  async function close() {
    if (closing) return;
    closing = true;
    try {
      await flushDraftSave();
      await win.close();
    } catch (e) {
      closing = false;
      error = String(e);
    }
  }

  async function discardAndClose() {
    if (closing) return;
    closing = true;
    confirmDiscard = false;
    clearTimeout(draftTimer);
    draftTimer = null;
    try {
      if (savingPromise) await savingPromise;
      if (draftId != null) await deleteDraft(draftId);
      draftId = null;
      draftDirty = false;
      await win.close();
    } catch (e) {
      closing = false;
      error = String(e);
    }
  }

  function onkeydown(e) {
    if (e.key === 'Escape' && !linkOpen) {
      if (confirmDiscard) confirmDiscard = false;
      else close();
    } else if (e.key === 'Enter' && e.ctrlKey) {
      e.preventDefault();
      send();
    }
  }
</script>

<svelte:window {onkeydown} />

<div class="window" class:maximized>
  <TitleBar title={subject.trim() || $t("Новое письмо")} {middleClickMinimize} onclose={close} />

  <main class="panel compose">
    <div class="fields">
      <div class="row">
        <span>{$t("От")}</span>
        <Select bind:value={from} label={$t("Отправитель")} options={(init?.accounts ?? []).map((a) => ({ value: a, label: a }))} onchange={markChanged} />
      </div>
      <label>
        <span>{$t("Кому")}</span>
        <input bind:value={to} oninput={markChanged} placeholder={$t("адрес@пример.ру, ещё@пример.ру")} spellcheck="false" />
        {#if !showCc}<button class="link" onclick={() => (showCc = true)}>{$t("Копия")}</button>{/if}
      </label>
      {#if showCc}
        <label>
          <span>{$t("Копия")}</span>
          <input bind:value={cc} oninput={markChanged} spellcheck="false" />
        </label>
        <label>
          <span>{$t("Скрытая")}</span>
          <input bind:value={bcc} oninput={markChanged} spellcheck="false" placeholder={$t("получатели не увидят этих адресов")} />
        </label>
      {/if}
      <label>
        <span>{$t("Тема")}</span>
        <input bind:value={subject} oninput={markChanged} />
      </label>
    </div>

    <div class="toolbar">
      {#if mode === 'html'}
        <!-- mousedown preventDefault: кнопки не забирают выделение у редактора -->
        <button title={$t("Жирный (Ctrl+B)")} onmousedown={(e) => e.preventDefault()} onclick={() => format('bold')}><b>{$t("Ж")}</b></button>
        <button title={$t("Курсив (Ctrl+I)")} onmousedown={(e) => e.preventDefault()} onclick={() => format('italic')}><i>{$t("К")}</i></button>
        <button title={$t("Подчёркнутый (Ctrl+U)")} onmousedown={(e) => e.preventDefault()} onclick={() => format('underline')}><u>{$t("Ч")}</u></button>
        <button title={$t("Зачёркнутый")} onmousedown={(e) => e.preventDefault()} onclick={() => format('strikeThrough')}><s>{$t("З")}</s></button>
        <span class="sep"></span>
        <button title={$t("Маркированный список")} onmousedown={(e) => e.preventDefault()} onclick={() => format('insertUnorderedList')}>•≡</button>
        <button title={$t("Нумерованный список")} onmousedown={(e) => e.preventDefault()} onclick={() => format('insertOrderedList')}>1≡</button>
        <button title={$t("Цитата")} onmousedown={(e) => e.preventDefault()} onclick={() => format('formatBlock', 'blockquote')}>❝</button>
        <button title={$t("Ссылка")} onmousedown={(e) => e.preventDefault()} onclick={openLink}>🔗</button>
        <button title={$t("Убрать форматирование")} onmousedown={(e) => e.preventDefault()} onclick={() => format('removeFormat')}>⌫</button>
        {#if linkOpen}
          <form class="linkform" onsubmit={applyLink}>
            <!-- svelte-ignore a11y_autofocus -->
            <input bind:value={linkUrl} autofocus spellcheck="false" />
            <button class="ok">OK</button>
            {#if linkRemovable}<button type="button" class="ok" onclick={removeLink}>{$t("Убрать ссылку")}</button>{/if}
          </form>
        {/if}
      {/if}
      <div class="modes">
        <button class:active={mode === 'html'} onclick={() => switchMode('html')}>HTML</button>
        <button class:active={mode === 'text'} onclick={() => switchMode('text')}>{$t("Текст")}</button>
        <button class:active={mode === 'code'} title={$t("HTML-код письма")} onclick={() => switchMode('code')}>{$t("Код")}</button>
      </div>
    </div>

    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div
      class="editor"
      class:hidden={mode !== 'html'}
      contenteditable="true"
      role="textbox"
      aria-multiline="true"
      tabindex="0"
      bind:this={editor}
      oninput={markChanged}
      onpaste={onPaste}
      ondrop={onDrop}
    ></div>
    {#if mode === 'text'}
      <textarea class="editor" bind:value={text} oninput={markChanged} placeholder={$t("Текст письма")}></textarea>
    {:else if mode === 'code'}
      <textarea class="editor code" bind:value={code} oninput={markChanged} spellcheck="false"></textarea>
    {/if}

    {#if attachments.length}
      <div class="attachments">
        {#each attachments as a (a.id)}
          <span class="file" title={a.name}>
            <Icon name="file" size={14} />
            <span class="fname">{a.name}</span>
            <span class="fsize">{size(a.size)}</span>
            <button aria-label={$t("Убрать")} onclick={() => { attachments = attachments.filter((x) => x.id !== a.id); markChanged(); }}>×</button>
          </span>
        {/each}
      </div>
    {/if}

    {#if error}<div class="error">{$t(error)}</div>{/if}
    {#if draftError}<div class="error">{$t("Не удалось сохранить черновик:")} {draftError}</div>{/if}

    <footer>
      {#if confirmDiscard}
        <span class="muted">{$t("Удалить черновик?")}</span>
        <button class="secondary" onclick={discardAndClose}>{$t("Удалить")}</button>
        <button class="secondary" onclick={() => (confirmDiscard = false)}>{$t("Продолжить писать")}</button>
      {:else}
        <button class="secondary" onclick={attach}>{$t("📎 Прикрепить")}</button>
        {#if draftId != null || touched}
          <button class="secondary" onclick={() => (confirmDiscard = true)}>{$t("Удалить черновик")}</button>
        {/if}
        <span class="muted">
          {#if attachments.length}{size(totalSize)} {$t("из 25 МБ ·")}{/if}
          {#if draftStatus === 'saving'}{$t("Сохраняю черновик…")} · {:else if draftStatus === 'saved'}{$t("Черновик сохранён")} · {/if}
          {$t("Ctrl+Enter — отправить")}
        </span>
        <button class="primary" disabled={sending || !init?.accounts.length} onclick={send}>
          {sending ? $t("Отправка…") : $t("Отправить")}
        </button>
      {/if}
    </footer>
  </main>
</div>

<style>
  .window {
    position: fixed;
    inset: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    border-radius: 12px;
    border: 1px solid rgba(var(--ink), 0.14);
    background: var(--window-tint);
  }
  .window.maximized {
    border-radius: 0;
    border: 0;
  }

  .compose {
    flex: 1;
    min-height: 0;
    margin: 4px 16px 16px;
    padding: 6px 18px 16px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .fields {
    display: flex;
    flex-direction: column;
  }
  label,
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 40px;
    border-bottom: 1px solid var(--glass-border);
  }
  label span,
  .row > span {
    width: 52px;
    flex: none;
    color: var(--muted);
    font-size: 13px;
  }
  input {
    flex: 1;
    min-width: 0;
    height: 38px;
    border: 0;
    outline: none;
    background: transparent;
    font: inherit;
    color: inherit;
    user-select: text;
  }
  .link {
    flex: none;
    color: var(--muted);
    font-size: 13px;
  }
  .link:hover {
    color: var(--text);
  }

  .toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px;
  }
  .toolbar > button,
  .modes button {
    min-width: 30px;
    height: 30px;
    padding: 0 8px;
    border-radius: 7px;
    font-size: 14px;
  }
  .toolbar > button:hover {
    background: rgba(var(--ink), 0.1);
  }
  .sep {
    width: 1px;
    height: 18px;
    margin: 0 4px;
    background: var(--glass-border);
  }
  .linkform {
    display: flex;
    gap: 4px;
  }
  .linkform input {
    width: 240px;
    height: 30px;
    padding: 0 10px;
    border-radius: 7px;
    border: 1px solid var(--accent);
    background: rgba(var(--ink), 0.06);
  }
  .linkform .ok {
    height: 30px;
    padding: 0 10px;
    border-radius: 7px;
    background: var(--accent-soft);
  }
  .modes {
    margin-left: auto;
    display: flex;
    padding: 2px;
    border-radius: 9px;
    background: rgba(var(--ink), 0.06);
  }
  .modes button {
    font-size: 12.5px;
    color: var(--muted);
  }
  .modes button.active {
    background: var(--accent-soft);
    color: var(--text);
  }

  .editor {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    /* Цитата чужого письма со стилями вроде position:fixed не должна перекрывать поля окна. */
    contain: paint;
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px solid var(--glass-border);
    background: rgba(var(--ink), 0.04);
    outline: none;
    font: 15px/1.6 var(--font);
    color: inherit;
    resize: none;
    user-select: text;
    overflow-wrap: anywhere;
    /* Цитата чужого письма не может вылезти поверх интерфейса (position: fixed и т.п.). */
    contain: paint;
    transform: translateZ(0);
  }
  .editor.code {
    font-family: ui-monospace, 'JetBrains Mono', 'DejaVu Sans Mono', monospace;
    font-size: 12.5px;
    white-space: pre-wrap;
  }
  .editor:focus {
    border-color: var(--accent);
  }
  .editor.hidden {
    display: none;
  }
  .editor :global(blockquote) {
    margin: 0 0 0 4px;
    padding-left: 12px;
    border-left: 2px solid var(--accent);
    color: var(--muted);
  }
  .editor :global(a) {
    color: var(--accent);
  }
  .editor :global(img) {
    max-width: 100%;
    height: auto;
  }
  .editor :global(.fwd) {
    color: var(--muted);
  }

  .attachments {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .file {
    display: flex;
    align-items: center;
    gap: 6px;
    max-width: 280px;
    height: 30px;
    padding: 0 6px 0 10px;
    border-radius: 15px;
    background: rgba(var(--ink), 0.08);
    font-size: 12.5px;
  }
  .fname {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fsize {
    color: var(--muted);
    flex: none;
  }
  .file button {
    width: 20px;
    height: 20px;
    border-radius: 50%;
    flex: none;
  }
  .file button:hover {
    background: rgba(var(--ink), 0.15);
  }

  .error {
    padding: 8px 12px;
    border-radius: 9px;
    background: rgba(255, 79, 120, 0.18);
    color: var(--danger-text);
    font-size: 13px;
    user-select: text;
  }

  footer {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .muted {
    flex: 1;
    min-width: 0;
    color: var(--muted);
    font-size: 12.5px;
  }
  .primary,
  .secondary {
    height: 36px;
    padding: 0 18px;
    border-radius: 9px;
    flex: none;
  }
  .primary {
    background: var(--accent-strong);
    color: #fff;
  }
  .primary:disabled {
    opacity: 0.6;
  }
  .secondary {
    background: rgba(var(--ink), 0.1);
  }
  .secondary:hover {
    background: rgba(var(--ink), 0.18);
  }
</style>
