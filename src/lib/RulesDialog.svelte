<script>
  import { untrack } from 'svelte';
  import { covers } from './covers.js';
  import { t } from './i18n.js';
  import Icon from './Icon.svelte';
  import Select from './Select.svelte';
  import { listRules, saveRule, deleteRule } from './api.js';

  let { account, target = null, folders = [], onclose } = $props();

  const FIELDS = ['from', 'to', 'subject'];
  const FIELD_LABELS = { from: 'От кого', to: 'Кому', subject: 'Тема' };
  // «Важные» — виртуальная папка, остальные служебные не годятся для входящих писем.
  const HIDDEN_TARGETS = new Set(['inbox', 'starred', 'sent', 'drafts']);

  const targets = $derived((folders ?? []).filter((folder) => !HIDDEN_TARGETS.has(folder.id)));
  const fieldOptions = $derived(FIELDS.map((value) => ({ value, label: $t(FIELD_LABELS[value]) })));

  function folderLabel(folder) {
    return folder.custom ? folder.name : $t(folder.name);
  }

  const targetOptions = $derived([
    { value: '', label: $t('Выберите папку') },
    ...targets.map((folder) => ({ value: folder.id, label: folderLabel(folder) })),
  ]);

  function folderName(id) {
    const folder = (folders ?? []).find((f) => f.id === id);
    if (folder) return folderLabel(folder);
    return id.startsWith('f:') ? id.slice(2) : $t(id);
  }

  let form = $state(untrack(() => ({ field: 'from', value: '', target: target ?? '', enabled: true })));
  let editingId = $state(null);
  let rules = $state([]);
  let loading = $state(true);
  let busy = $state(false);
  let error = $state('');

  $effect(() => {
    if (form.target && !targets.some((folder) => folder.id === form.target)) {
      form.target = '';
    }
  });

  function initialTarget() {
    return target && targets.some((folder) => folder.id === target) ? target : '';
  }

  const placeholder = $derived(form.field === 'subject' ? $t('Например: часть темы') : $t('Например: адрес, домен или имя'));

  const load = () =>
    listRules()
      .then((all) => {
        rules = all.filter((rule) => rule.account === account);
      })
      .catch((err) => {
        error = String(err);
      })
      .finally(() => {
        loading = false;
      });
  load();

  function reset() {
    editingId = null;
    form = { field: 'from', value: '', target: initialTarget(), enabled: true };
    error = '';
  }

  function edit(rule) {
    editingId = rule.id;
    form = { field: rule.field, value: rule.value, target: rule.target, enabled: rule.enabled };
    error = '';
  }

  async function save(e) {
    e.preventDefault();
    if (busy || !form.value.trim() || !form.target) return;
    busy = true;
    error = '';
    try {
      const saved = await saveRule({
        id: editingId,
        account,
        field: form.field,
        value: form.value.trim(),
        target: form.target,
        enabled: form.enabled,
      });
      if (editingId == null) rules = [...rules, saved];
      else rules = rules.map((rule) => (rule.id === saved.id ? saved : rule));
      reset();
    } catch (err) {
      error = String(err);
    } finally {
      busy = false;
    }
  }

  async function toggle(rule, enabled) {
    error = '';
    try {
      const saved = await saveRule({ ...rule, enabled });
      rules = rules.map((item) => (item.id === saved.id ? saved : item));
      if (editingId === saved.id) form.enabled = saved.enabled;
    } catch (err) {
      error = String(err);
    }
  }

  async function remove(rule) {
    error = '';
    try {
      await deleteRule(rule.id);
      rules = rules.filter((item) => item.id !== rule.id);
      if (editingId === rule.id) reset();
    } catch (err) {
      error = String(err);
    }
  }

  function onkeydown(e) {
    if (e.key === 'Escape' && !busy) onclose();
  }
</script>

<svelte:window {onkeydown} />

<div class="overlay" use:covers role="presentation" onclick={(e) => e.target === e.currentTarget && !busy && onclose()}>
  <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="rules-title">
    <header>
      <div class="titles">
        <h2 id="rules-title">{$t('Правила сортировки')}</h2>
        <div class="account">{account}</div>
      </div>
      <button class="close" aria-label={$t('Закрыть')} title={$t('Закрыть')} onclick={onclose}>
        <Icon name="x" size={16} />
      </button>
    </header>

    <div class="existing">
      {#if loading}
        <div class="muted empty">{$t('Загружаю…')}</div>
      {:else if rules.length === 0}
        <div class="muted empty">{$t('Правил пока нет')}</div>
      {:else}
        <ul>
          {#each rules as rule (rule.id)}
            <li class:disabled={!rule.enabled}>
              <input
                type="checkbox"
                checked={rule.enabled}
                aria-label={$t('Правило включено')}
                title={$t('Правило включено')}
                onchange={(e) => toggle(rule, e.currentTarget.checked)}
              />
              <button class="summary" onclick={() => edit(rule)} title={$t('Изменить правило')}>
                <span class="field">{$t(FIELD_LABELS[rule.field] ?? rule.field)}</span>
                <span class="value">{rule.value}</span>
                <span class="arrow">→</span>
                <span class="target">{folderName(rule.target)}</span>
              </button>
              <button class="icon" aria-label={$t('Изменить правило')} title={$t('Изменить правило')} onclick={() => edit(rule)}>
                <Icon name="pencil" size={14} />
              </button>
              <button class="icon danger" aria-label={$t('Удалить правило')} title={$t('Удалить правило')} onclick={() => remove(rule)}>
                <Icon name="trash" size={14} />
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </div>

    <form class="rule-form" onsubmit={save}>
      <h3>{editingId == null ? $t('Новое правило') : $t('Изменить правило')}</h3>
      <div class="row">
        <Select bind:value={form.field} label={$t('Условие')} options={fieldOptions} />
        <input bind:value={form.value} placeholder={placeholder} maxlength="512" required />
      </div>
      <div class="row">
        <Select bind:value={form.target} label={$t('Папка назначения')} options={targetOptions} />
        <button class="primary" type="submit" disabled={busy || !form.value.trim() || !form.target}>
          {busy ? $t('Сохраняю…') : editingId == null ? $t('Создать правило') : $t('Сохранить')}
        </button>
        {#if editingId != null}
          <button class="secondary" type="button" onclick={reset}>{$t('Отмена')}</button>
        {/if}
      </div>
      {#if error}<div class="error">{$t(error)}</div>{/if}
      <p class="hint">{$t('Правило применяется к новым письмам во «Входящих»')}</p>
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
    width: min(620px, calc(100% - 48px));
    max-height: calc(100% - 48px);
    overflow-y: auto;
    padding: 20px 22px 16px;
    border-radius: var(--radius);
    background: var(--surface);
    border: 1px solid var(--glass-border);
    box-shadow: 0 20px 60px rgba(0, 0, 0, 0.45);
  }

  header {
    display: flex;
    align-items: flex-start;
    gap: 12px;
  }
  .titles {
    flex: 1;
    min-width: 0;
  }
  h2 {
    margin: 0;
    font-size: 16px;
    font-weight: 500;
  }
  .account {
    margin-top: 3px;
    color: var(--muted);
    font-size: 13px;
    overflow-wrap: anywhere;
  }
  .close {
    flex: none;
    display: grid;
    place-items: center;
    width: 30px;
    height: 30px;
    border-radius: 8px;
    color: var(--muted);
  }
  .close:hover {
    background: rgba(var(--ink), 0.08);
    color: inherit;
  }

  .existing {
    margin-top: 14px;
  }
  .empty {
    padding: 14px 12px;
    border-radius: 9px;
    background: rgba(var(--ink), 0.04);
    font-size: 13px;
    text-align: center;
  }
  .muted {
    color: var(--muted);
  }

  ul {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-height: 220px;
    overflow-y: auto;
  }
  li {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px;
    border-radius: 9px;
    background: rgba(var(--ink), 0.05);
  }
  li.disabled .summary {
    opacity: 0.55;
  }
  .summary {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    padding: 0 2px;
    text-align: left;
    font-size: 13px;
  }
  .summary .field {
    flex: none;
    color: var(--muted);
  }
  .summary .value {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .summary .arrow {
    flex: none;
    color: var(--muted);
  }
  .summary .target {
    flex: none;
    max-width: 45%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .icon {
    flex: none;
    display: grid;
    place-items: center;
    width: 28px;
    height: 28px;
    border-radius: 7px;
    color: var(--muted);
  }
  .icon:hover {
    background: rgba(var(--ink), 0.08);
    color: inherit;
  }
  .icon.danger:hover {
    color: var(--danger);
  }

  .rule-form {
    display: flex;
    flex-direction: column;
    gap: 10px;
    margin-top: 16px;
    padding-top: 14px;
    border-top: 1px solid var(--glass-border);
  }
  h3 {
    margin: 0;
    font-size: 13px;
    font-weight: 500;
    color: var(--muted);
  }
  .row {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .row input {
    flex: 1;
    min-width: 0;
    height: 34px;
    padding: 0 10px;
    border-radius: 9px;
    border: 1px solid var(--glass-border);
    background: rgba(var(--ink), 0.06);
    color: inherit;
    font: inherit;
  }
  .row input:focus {
    outline: none;
    border-color: var(--accent);
  }
  .row :global(.select) {
    flex: 0 1 160px;
  }
  .row button {
    flex: none;
    height: 34px;
    padding: 0 14px;
    border-radius: 9px;
  }
  .row button:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .primary {
    background: var(--accent-strong);
    color: #fff;
  }
  .primary:hover:not(:disabled) {
    filter: brightness(1.1);
  }
  .secondary {
    background: rgba(var(--ink), 0.1);
  }
  .secondary:hover {
    background: rgba(var(--ink), 0.18);
  }
  .hint {
    margin: 0;
    color: var(--muted);
    font-size: 12px;
    line-height: 1.4;
  }
  .error {
    padding: 8px 12px;
    border-radius: 9px;
    background: rgba(255, 79, 120, 0.18);
    color: var(--danger-text);
    font-size: 13px;
  }
</style>
