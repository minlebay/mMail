<script>
  import { t } from './i18n.js';
  import Icon from './Icon.svelte';
  import { showContextMenu } from './contextMenu.js';
  import { getMessage, writeClipboard, setSenderTrusted, saveAttachment, openSavedAttachment, revealSavedAttachment, messageCalendarInvite, translateMessage, mailViewLoad, mailViewVisible, mailViewBounds, mailViewZoom, mailLinkHover } from './api.js';
  import { covered } from './covers.js';
  import { translateRequest, TARGET_LANGUAGES } from './translate.js';
  import Select from './Select.svelte';
  import { addrs, full } from './addresses.js';
  import { darkScheme } from './themes.js';
  import { listen } from '@tauri-apps/api/event';

  // Документ письма собирает ядро (sanitize::wrap_message, начинается с его <html>); схему окна
  // передаём атрибутом — стили обеих схем уже в нём.
  // Вид письма отвечает на prefers-color-scheme по теме системы, а не по схеме mMail: тёмные стили
  // письма включились бы на нашем светлом фоне. Запросы схемы переписываем в заведомо
  // истинное или ложное условие.
  const schemeQuery = /prefers-color-scheme\s*:\s*(dark|light)/gi;
  // data-soft включает свечение вокруг холста письма. У письма с холстом схема — его собственная
  // (белый холст = светлая), иначе тёмные стили письма легли бы на белый.
  const withScheme = (doc, dark, soft = false) => {
    const aligned = doc.replace(schemeQuery, (_, s) => ((s.toLowerCase() === 'dark') === dark ? 'min-width:0px' : 'min-width:100000px'));
    return aligned.replace('<html>', `<html${dark ? '' : ' data-scheme="light"'}${soft ? ' data-soft' : ''}>`);
  };

  let { id, onreply, softEdges = true, calendarConnected = false, onaddtocalendar, onconnectcalendar } = $props();

  // Тело письма показывает отдельный WebKit поверх страницы (mailview.rs), как messagepane у
  // Thunderbird: Ctrl + колёсико там — родной масштаб движка. Страница только говорит, где
  // место под письмо (.frame), какой документ показать и когда спрятать (диалог поверх).
  let mailZoom = $state(1);
  let frame = $state();
  $effect(() => {
    const stop = listen('mail-zoom', (e) => (mailZoom = e.payload.zoom));
    return () => stop.then((f) => f());
  });

  let msg = $state(null);
  let error = $state('');
  let loadingRemote = $state(false);
  // Приглашение на встречу из вложенного text/calendar.
  let invite = $state(null);
  let inviteRequest = 0;
  // Адрес ссылки под курсором — его присылает вид письма (mailview.rs). Событие несёт только
  // сигнал, сам адрес забираем командой: так он не попадает в другие окна.
  let hoveredLink = $state('');
  let hoverRevision = 0;
  let request = 0;

  $effect(() => {
    const current = id;
    msg = null;
    error = '';
    hoveredLink = '';
    saved = {};
    saveError = '';
    openError = '';
    translation = null;
    invite = null;
    inviteRequest++;
    if (current != null) load(current, false);
  });

  $effect(() => {
    const stop = listen('mail-link-hover', async () => {
      try {
        const state = await mailLinkHover();
        if (state.revision >= hoverRevision) {
          hoverRevision = state.revision;
          hoveredLink = state.url ?? '';
        }
      } catch {}
    });
    return () => stop.then((f) => f());
  });

  // Перевод: null — оригинал; { loading } — ждём переводчик; { srcdoc, sourceLanguage } — готово.
  let translation = $state(null);
  let translationError = $state('');

  // Что показать в виде письма: перевод (без холста, в схеме окна) или само письмо.
  const mailDoc = $derived(
    !msg ? null
    : translation?.srcdoc ? withScheme(translation.srcdoc, $darkScheme)
    : withScheme(msg.srcdoc, msg.canvas ? msg.canvas === 'dark' : $darkScheme, softEdges && !!msg.canvas),
  );
  $effect(() => {
    if (mailDoc) mailViewLoad(mailDoc);
  });
  // Диалог поверх (use:covers) прячет письмо, не перезагружая: прокрутка сохраняется.
  $effect(() => {
    mailViewVisible(!!mailDoc && $covered === 0);
  });
  $effect(() => () => mailViewVisible(false));
  // Место под письмо: при любом изменении размеров страницы, панелей и шапки письма.
  $effect(() => {
    if (!frame) return;
    const send = () => {
      const r = frame.getBoundingClientRect();
      mailViewBounds(r.left, r.top, r.width, r.height);
    };
    send();
    const observer = new ResizeObserver(send);
    observer.observe(frame);
    observer.observe(document.documentElement);
    addEventListener('resize', send);
    return () => {
      observer.disconnect();
      removeEventListener('resize', send);
    };
  });

  // target — язык, выбранный в плашке перевода (ядро его запоминает); без него — последний выбранный.
  async function translate(target = null) {
    const current = id;
    translationError = '';
    translation = { loading: true, targetLanguage: target ?? translation?.targetLanguage };
    try {
      const result = await translateMessage(current, target);
      if (current === id) translation = result;
    } catch (e) {
      if (current === id) {
        translation = null;
        translationError = String(e);
      }
    }
  }

  // «Перевести письмо» из меню списка писем.
  $effect(() => {
    const request = $translateRequest;
    if (request && request.id === id) {
      translateRequest.set(null);
      translate();
    }
  });

  // Ящик мог ещё подключаться, когда письмо выбрали. Ядро ждёт подключения, но если
  // оно не успело — повторяем, как только синхронизация сообщит о готовности.
  const stillConnecting = (text) => /ящик ещё подключается|account is still connecting/.test(String(text));

  $effect(() => {
    const stop = listen('mailbox-changed', () => {
      if (id != null && stillConnecting(error)) load(id, false);
    });
    return () => stop.then((f) => f());
  });

  async function load(current, showRemote) {
    const mine = ++request;
    error = '';
    try {
      const m = await getMessage(current, showRemote);
      if (mine === request) {
        msg = m;
        // Календарь разбираем только у письма с подходящим вложением или текстом
        // приглашения в теле: за исходником остальных писем не ходим.
        const calendar = m.attachments.some((a) => a.mime === 'text/calendar' || a.mime === 'application/ics' || /\.ics$/i.test(a.name));
        if (!invite && (calendar || /BEGIN:VCALENDAR/i.test(m.srcdoc))) {
          loadInvite(m.id);
        }
      }
    } catch (e) {
      if (mine === request) error = String(e);
    }
  }

  async function loadInvite(current) {
    const mine = ++inviteRequest;
    try {
      const value = await messageCalendarInvite(current);
      if (mine === inviteRequest) invite = value;
    } catch {
      if (mine === inviteRequest) invite = null;
    }
  }

  async function showRemote() {
    loadingRemote = true;
    await load(msg.id, true);
    loadingRemote = false;
  }

  let saved = $state({});
  let saveError = $state('');
  let openError = $state('');

  const size = (bytes) =>
    bytes < 1024 ? `${bytes} ${$t("Б")}` : bytes < 1048576 ? `${(bytes / 1024).toFixed(0)} ${$t("КБ")}` : `${(bytes / 1048576).toFixed(1)} ${$t("МБ")}`;

  async function save(index) {
    saveError = '';
    openError = '';
    const previous = saved[index];
    saved = { ...saved, [index]: 'saving' };
    try {
      const ok = await saveAttachment(msg.id, index);
      saved = { ...saved, [index]: ok ? 'done' : previous };
    } catch (e) {
      saved = { ...saved, [index]: previous };
      saveError = String(e);
    }
  }

  async function openFile(index) {
    openError = '';
    try {
      await openSavedAttachment(msg.id, index);
    } catch (e) {
      openError = String(e);
    }
  }

  async function revealFile(index) {
    openError = '';
    try {
      await revealSavedAttachment(msg.id, index);
    } catch (e) {
      openError = String(e);
    }
  }

  async function trust(trusted) {
    await setSenderTrusted(msg.fromAddr, trusted);
    loadingRemote = trusted;
    await load(msg.id, trusted);
    loadingRemote = false;
  }

  function menu(event) {
    // Keep native copying for selected text and editable controls.
    if (!msg || window.getSelection()?.toString() || event.target.closest('input, textarea, [contenteditable]')) return;
    const recipients = [...msg.to, ...msg.cc];
    // Щелчок по одному адресу в шапке — сначала он сам.
    const clicked = event.target.closest('[data-addr]')?.dataset.addr;
    showContextMenu(event, [
      ...(clicked ? [{ label: 'Копировать адрес', run: () => writeClipboard(clicked) }, { separator: true }] : []),
      { label: 'Ответить', run: () => onreply(msg, 'reply') },
      { label: 'Переслать', run: () => onreply(msg, 'forward') },
      { separator: true },
      translation?.srcdoc
        ? { label: 'Показать оригинал', run: () => (translation = null) }
        : { label: 'Перевести письмо', disabled: !!translation?.loading, run: () => translate() },
      { separator: true },
      { label: 'Копировать адрес отправителя', run: () => writeClipboard(msg.fromAddr) },
      ...(recipients.length ? [{ label: 'Копировать адреса получателей', run: () => writeClipboard(addrs(recipients)) }] : []),
      { label: 'Копировать тему', run: () => writeClipboard(msg.subject) },
    ]);
  }

  function attachmentMenu(event, attachment) {
    showContextMenu(event, [
      { label: 'Сохранить вложение', disabled: saved[attachment.index] === 'saving', run: () => save(attachment.index) },
      { label: 'Копировать имя файла', run: () => writeClipboard(attachment.name) },
    ]);
  }

  const initial = (name) => name.trim().charAt(0).toUpperCase();
</script>

<article class="panel reader" oncontextmenu={menu}>
  {#if msg}
    <header>
      <h1>{msg.subject}</h1>
      <div class="sender">
        <div class="avatar">{initial(msg.fromName)}</div>
        <div class="who">
          <div class="name">
            <span class="clip" title={msg.fromName}>{msg.fromName}</span>
            {#if msg.auth === 'pass'}
              <span class="verified" title={$t("SPF, DKIM и DMARC пройдены")}><Icon name="shieldCheck" size={14} /></span>
            {/if}
          </div>
          <div class="addr clip"><span class="label">{$t('От')}</span><span data-addr={msg.fromAddr} title={msg.fromAddr}>{msg.fromAddr}</span></div>
          {#each [['Кому', msg.to], ['Копия', msg.cc]] as [label, list]}
            {#if list.length}
              <div class="addr clip" title={list.map(full).join(', ')}>
                <span class="label">{$t(label)}</span>{#each list as a, i}<span data-addr={a.addr}>{full(a)}</span>{#if i < list.length - 1}, {/if}{/each}
              </div>
            {/if}
          {/each}
        </div>
        <div class="date">{msg.date}</div>
      </div>

      {#each msg.warnings as w}
        <div class="banner danger"><Icon name="alert" size={15} /><span class="text">{$t(w)}</span></div>
      {/each}
      {#if invite}
        <div class="banner invite">
          <Icon name="calendar" size={15} />
          <span class="text">
            {#if invite.cancelled}
              {$t("Встреча отменена:")} <b>{invite.title || $t("Событие")}</b>
            {:else}
              {$t("Приглашение на встречу:")} <b>{invite.title || $t("Событие")}</b>
            {/if}
          </span>
          {#if !invite.cancelled && calendarConnected}
            <button class="chip" onclick={() => onaddtocalendar(invite)}>{$t("Добавить в календарь")}</button>
          {:else if !invite.cancelled}
            <button class="chip" onclick={onconnectcalendar}>{$t("Подключить календарь")}</button>
          {/if}
        </div>
      {/if}
      {#if msg.blockedRemote && !msg.remoteShown}
        <div class="banner">
          <Icon name="imageOff" size={15} />
          <span class="text">
            {$t("Внешние картинки скрыты:")} {msg.blockedRemote}
            {#if msg.trusted}
              <!-- Доверенный адрес, но DMARC не подтвердил, что письмо и правда от него: сами не загружаем. -->
              · <span title={$t("Подлинность письма не подтверждена — внешнее содержимое загружается только по кнопке")}>{$t("Отправитель не подтверждён")}</span>
            {/if}
          </span>
          <button class="chip" disabled={loadingRemote} onclick={showRemote}>
            {loadingRemote ? $t("Загрузка…") : $t("Показать")}
          </button>
          {#if msg.trusted}
            <button class="chip" disabled={loadingRemote} onclick={() => trust(false)}>{$t("Больше не доверять")}</button>
          {:else if msg.canTrust}
            <button class="chip" title={$t("Всегда показывать от {address}", { address: msg.fromAddr })} disabled={loadingRemote} onclick={() => trust(true)}>
              {$t("Всегда для {address}", { address: msg.fromAddr })}
            </button>
          {/if}
        </div>
      {:else if msg.remoteShown}
        <div class="banner">
          <Icon name="image" size={15} />
          <span class="text">
            {msg.trusted ? $t("Внешнее содержимое показывается: {address} в доверенных", { address: msg.fromAddr }) : $t("Внешнее содержимое показано")}
          </span>
          {#if msg.trusted}
            <button class="chip" onclick={() => trust(false)}>{$t("Больше не доверять")}</button>
          {:else if msg.canTrust}
            <button class="chip" title={$t("Всегда показывать от {address}", { address: msg.fromAddr })} onclick={() => trust(true)}>{$t("Всегда для {address}", { address: msg.fromAddr })}</button>
          {/if}
        </div>
      {/if}
      {#if translation}
        <div class="banner">
          <Icon name="globe" size={15} />
          <span class="text" class:inline={translation.targetLanguage}>
            {#if translation.loading}{$t("Перевожу…")}{:else}{$t("Переведено Google с {language} на", { language: translation.sourceLanguage ?? '?' })}{/if}
          </span>
          {#if translation.targetLanguage}
            <div class="target">
              <Select value={translation.targetLanguage} options={TARGET_LANGUAGES} label={$t("Язык перевода")} onchange={(lang) => translate(lang)} />
            </div>
          {/if}
          {#if !translation.loading}<button class="chip" onclick={() => (translation = null)}>{$t("Показать оригинал")}</button>{/if}
        </div>
      {/if}
      {#if translationError}
        <div class="banner danger"><Icon name="alert" size={15} /><span class="text">{translationError}</span></div>
      {/if}
    </header>

    <!-- Место под тело письма: его рисует нативный вид письма поверх страницы. -->
    <div class="frame" bind:this={frame} role="document" aria-label={translation?.srcdoc ? $t("Перевод письма") : $t("Содержимое письма")}></div>

    {#if msg.attachments.length}
      <div class="attachments">
        {#each msg.attachments as a (a.index)}
          <div class="file" role="group" aria-label={a.name} aria-busy={saved[a.index] === 'saving'} oncontextmenu={(event) => attachmentMenu(event, a)} class:dangerous={a.dangerous} title={a.dangerous ? $t("Исполняемый файл — запускайте, только если доверяете отправителю") : a.name}>
            <Icon name={a.dangerous ? 'alert' : 'paperclip'} size={14} />
            <span class="fname">{a.name}</span>
            <span class="fsize">{size(a.size)}</span>
            {#if saved[a.index] === 'done'}
              <span class="saved" title={$t("Сохранено")}><Icon name="check" size={13} /></span>
              <button class="open" onclick={() => openFile(a.index)} title={a.dangerous ? $t("Исполняемый файл — запускайте, только если доверяете отправителю") : $t("Открыть файл")}>
                <Icon name="file" size={13} />{$t("Открыть файл")}
              </button>
              <button class="open" onclick={() => revealFile(a.index)} title={$t("Открыть каталог")}>
                <Icon name="folder" size={13} />{$t("Открыть каталог")}
              </button>
            {/if}
            <button onkeydown={(event) => { if (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10')) attachmentMenu(event, a); }} class="save" class:spinning={saved[a.index] === 'saving'} disabled={saved[a.index] === 'saving'} onclick={() => save(a.index)} title={saved[a.index] === 'saving' ? $t("Сохраняю…") : saved[a.index] === 'done' ? $t("Скачать ещё раз") : $t("Сохранить")}>
              {#if saved[a.index] === 'saving'}<Icon name="refresh" size={14} />{:else}<Icon name="download" size={14} />{/if}
            </button>
          </div>
        {/each}
      </div>
      {#if saveError}
        <div class="banner danger"><Icon name="alert" size={15} /><span class="text">{$t("Не удалось сохранить вложение:")} {saveError}</span></div>
      {/if}
      {#if openError}
        <div class="banner danger"><Icon name="alert" size={15} /><span class="text">{$t("Не удалось открыть вложение:")} {openError}</span></div>
      {/if}
    {/if}

    <footer>
      <button class="action" onclick={() => onreply(msg, 'reply')}><Icon name="reply" />{$t("Ответить")}</button>
      <button class="action" onclick={() => onreply(msg, 'forward')}><Icon name="forward" />{$t("Переслать")}</button>
      <div class="link-hover" class:shown={hoveredLink} title={hoveredLink}>{hoveredLink}</div>
      {#if mailZoom !== 1}
        <button class="zoom-reset" title={$t("Вернуть масштаб письма")} onclick={() => mailViewZoom(1)}>{Math.round(mailZoom * 100)}%</button>
      {/if}
    </footer>
  {:else if error}
    <div class="placeholder">{$t("Не удалось открыть письмо:")} {$t(error)}</div>
  {:else if id == null}
    <div class="placeholder">{$t("Выберите письмо")}</div>
  {:else}
    <div class="placeholder">{$t("Загрузка…")}</div>
  {/if}
</article>

<style>
  .reader {
    display: flex;
    flex-direction: column;
    padding: 22px 24px 18px;
  }

  h1 {
    margin: 0 0 14px;
    font-size: 20px;
    font-weight: 500;
    user-select: text;
  }

  .sender {
    display: flex;
    align-items: flex-start;
    gap: 12px;
  }

  .avatar {
    width: 38px;
    height: 38px;
    flex: none;
    display: grid;
    place-items: center;
    border-radius: 50%;
    background: rgba(var(--ink), 0.14);
    font-weight: 600;
  }

  .who {
    flex: 1;
    min-width: 0;
    user-select: text;
  }
  .name {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: 15px;
  }
  .verified {
    flex: none;
    display: flex;
    color: var(--ok);
  }
  .clip {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .addr,
  .date {
    color: var(--muted);
    font-size: 13px;
  }
  .date {
    flex: none;
    white-space: nowrap;
  }
  .addr .label {
    display: inline-block;
    min-width: 3.5em;
    margin-right: 6px;
    opacity: 0.7;
  }

  .banner {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    margin-top: 12px;
    padding: 8px 12px;
    border-radius: 9px;
    background: rgba(var(--ink), 0.08);
    font-size: 13px;
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .banner .text {
    flex: 1 1 160px;
    min-width: 0;
  }
  /* «Переведено Google с en на [Русский ▾]» — список сразу за текстом, кнопка справа. */
  .banner .text.inline {
    flex: 0 1 auto;
  }
  .target {
    display: flex;
    width: 150px;
    margin-right: auto;
  }
  .target :global(.field) {
    height: 26px;
    border-radius: 13px;
    font-size: inherit;
  }
  .chip {
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
    height: 26px;
    padding: 0 12px;
    border-radius: 13px;
    background: rgba(var(--ink), 0.14);
    font-size: 12.5px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .chip:hover:not(:disabled) {
    background: rgba(var(--ink), 0.24);
  }
  .chip:disabled {
    opacity: 0.6;
    cursor: default;
  }
  .banner.danger {
    background: rgba(255, 79, 120, 0.18);
    color: var(--danger-text);
  }
  .banner.invite {
    background: var(--accent-soft);
  }

  /* Место под вид письма (mailview.rs). Шире панели на полосу прокрутки: она уходит в правый
     отступ панели. Мягкие края и маска — внутри документа письма (sanitize.rs). */
  .frame {
    flex: 1;
    min-height: 0;
    width: calc(100% + var(--scrollbar-size));
    margin-top: 16px;
  }

  .attachments {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    padding-top: 12px;
  }
  .file {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 8px;
    max-width: 100%;
    min-height: 32px;
    padding: 3px 4px 3px 12px;
    border-radius: 16px;
    background: rgba(var(--ink), 0.08);
    font-size: 13px;
  }
  .file.dangerous {
    background: rgba(255, 79, 120, 0.18);
    color: var(--danger-text);
  }
  .fname {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fsize {
    flex: none;
    color: var(--muted);
  }
  .saved {
    flex: none;
    display: flex;
    color: var(--ok);
  }
  .open {
    flex: none;
    display: flex;
    align-items: center;
    gap: 4px;
    height: 24px;
    padding: 0 9px;
    border-radius: 12px;
    background: rgba(var(--ink), 0.12);
    font-size: 12px;
    white-space: nowrap;
  }
  .open:hover {
    background: rgba(var(--ink), 0.22);
  }
  .save {
    flex: none;
    width: 26px;
    height: 26px;
    display: grid;
    place-items: center;
    border-radius: 50%;
  }
  .save:hover:not(:disabled) {
    background: rgba(var(--ink), 0.16);
  }
  .save.spinning :global(svg) {
    animation: spin 0.7s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  footer {
    display: flex;
    align-items: center;
    gap: 10px;
    padding-top: 12px;
  }
  /* Строка состояния ссылки: место зарезервировано всегда, чтобы подвал не прыгал. */
  .link-hover {
    flex: 1;
    min-width: 0;
    margin-left: 4px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--muted);
    font: 12px/1.4 ui-monospace, 'JetBrains Mono', monospace;
    opacity: 0;
    transition: opacity 0.12s;
  }
  .link-hover.shown {
    opacity: 1;
  }
  .zoom-reset {
    flex: none;
    height: 26px;
    padding: 0 10px;
    border-radius: 13px;
    background: rgba(var(--ink), 0.1);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }
  .zoom-reset:hover {
    background: rgba(var(--ink), 0.22);
  }

  .action {
    display: flex;
    align-items: center;
    gap: 10px;
    height: 38px;
    padding: 0 16px;
    border-radius: 9px;
    background: rgba(var(--ink), 0.12);
  }
  .action:hover {
    background: rgba(var(--ink), 0.2);
  }

  .placeholder {
    margin: auto;
    color: var(--muted);
  }
</style>
