<script>
  import { covers } from './covers.js';
  import { t } from './i18n.js';
  import { createFolder } from './api.js';

  let { account, onclose, oncreated = null } = $props();

  let name = $state('');
  let busy = $state(false);
  let error = $state('');
  let input = $state();

  $effect(() => input?.focus());

  function onkeydown(e) {
    if (e.key === 'Escape' && !busy) onclose();
  }

  async function submit(e) {
    e.preventDefault();
    if (busy || !name.trim()) return;
    busy = true;
    error = '';
    try {
      await createFolder(account, name.trim());
      oncreated?.();
      onclose();
    } catch (err) {
      error = String(err);
    } finally {
      busy = false;
    }
  }
</script>

<svelte:window {onkeydown} />

<div class="overlay" use:covers role="presentation" onclick={(e) => e.target === e.currentTarget && !busy && onclose()}>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="folder-title">
    <form class="form" onsubmit={submit}>
      <h2 id="folder-title">{$t('Новая папка')}</h2>
      <div class="account">{account}</div>
      <label class="label" for="folder-name">{$t('Название папки')}</label>
      <!-- svelte-ignore a11y_autofocus -->
      <input id="folder-name" bind:this={input} bind:value={name} maxlength="255" placeholder={$t('Например: Работа/Проекты')} autofocus />
      <p class="hint">{$t('Для вложенных папок разделяйте части косой чертой. В Gmail папка — это метка.')}</p>
      {#if error}<div class="error">{$t(error)}</div>{/if}
      <div class="buttons">
        <button type="button" class="secondary" disabled={busy} onclick={onclose}>{$t('Отмена')}</button>
        <button type="submit" class="primary" disabled={busy || !name.trim()}>{busy ? $t('Создаю…') : $t('Создать')}</button>
      </div>
    </form>
  </div>
</div>

<style>
  .overlay {
    position: fixed;
    inset: 0;
    z-index: 10;
    display: grid;
    place-items: center;
    background: rgba(10, 8, 18, 0.55);
    border-radius: 12px;
  }

  .dialog {
    width: min(440px, calc(100% - 48px));
    padding: 20px 22px 16px;
    border-radius: var(--radius);
    background: var(--surface);
    border: 1px solid var(--glass-border);
    box-shadow: 0 20px 60px rgba(0, 0, 0, 0.45);
  }

  .form {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  h2 {
    margin: 0;
    font-size: 16px;
    font-weight: 500;
  }

  .account {
    color: var(--muted);
    font-size: 13px;
    overflow-wrap: anywhere;
  }

  .label {
    margin-top: 8px;
    color: var(--muted);
    font-size: 13px;
  }

  input {
    height: 36px;
    padding: 0 10px;
    border-radius: 9px;
    border: 1px solid var(--glass-border);
    background: rgba(var(--ink), 0.06);
    color: inherit;
    font: inherit;
  }
  input:focus {
    outline: none;
    border-color: var(--accent);
  }

  .hint {
    margin: 0;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.4;
  }

  .error {
    margin-top: 6px;
    padding: 8px 12px;
    border-radius: 9px;
    background: rgba(255, 79, 120, 0.18);
    color: var(--danger-text);
    font-size: 13px;
  }

  .buttons {
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    margin-top: 12px;
  }

  .buttons button {
    height: 36px;
    padding: 0 16px;
    border-radius: 9px;
  }
  .buttons button:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .secondary {
    background: rgba(var(--ink), 0.1);
  }
  .secondary:hover:not(:disabled) {
    background: rgba(var(--ink), 0.18);
  }
  .primary {
    background: var(--accent-strong);
    color: #fff;
  }
  .primary:hover:not(:disabled) {
    filter: brightness(1.1);
  }
</style>
