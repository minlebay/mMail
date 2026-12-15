<script>
  import { t } from './i18n.js';
  import Icon from './Icon.svelte';

  // Низ боковой панели (почта и календарь): настройки, проверить почту и обновления;
  // масштаб интерфейса — у правого края.
  let {
    zoom,
    onzoom,
    oncheck,
    onsettings,
    update = null,
    updateNotice = '',
    updateChecking = false,
    updateInstalling = false,
    oncheckupdate = null,
    onupdate = null,
  } = $props();

  let zoomOpen = $state(false);
  let root = $state();
  // Крутится, пока ядро проверяет ящики; не меньше оборота, чтобы клик был заметен.
  let checking = $state(false);
  async function check() {
    if (checking) return;
    checking = true;
    try {
      await Promise.all([oncheck(), new Promise((r) => setTimeout(r, 700))]);
    } finally {
      checking = false;
    }
  }
  const percent = (z) => `${Math.round(z * 100)}%`;

  // Панель обрезает всё, что за её краями, поэтому подложку на всё окно не ставим —
  // закрываем по нажатию вне блока.
  function outside(event) {
    if (zoomOpen && !root?.contains(event.target)) zoomOpen = false;
  }
</script>

<svelte:window onpointerdown={outside} />

<div class="wrap" bind:this={root}>
  {#if update?.available || updateNotice}
    <div class="update-status" class:available={update?.available} role="status">
      {#if update?.available}
        {$t("Доступно обновление {version}", { version: update.latestVersion })}
      {:else}
        {$t(updateNotice)}
      {/if}
    </div>
  {/if}
  {#if update?.available}
    <button
      class="update-banner"
      disabled={updateInstalling}
      title={$t("Обновить до {version}", { version: update.latestVersion })}
      onclick={() => onupdate?.()}
    >
      <Icon name="download" size={14} />
      <span>{updateInstalling ? $t("Скачиваю…") : $t("Обновить до {version}", { version: update.latestVersion })}</span>
    </button>
  {/if}
  <div class="controls">
    {#if zoomOpen}
      <div class="popover">
        <button class="step" aria-label={$t("Уменьшить")} onclick={() => onzoom(zoom - 0.1)}>−</button>
        <input
          type="range"
          min="0.5"
          max="2"
          step="0.05"
          value={zoom}
          oninput={(e) => onzoom(Number(e.currentTarget.value))}
          aria-label={$t("Масштаб")}
        />
        <button class="step" aria-label={$t("Увеличить")} onclick={() => onzoom(zoom + 0.1)}>+</button>
      </div>
    {/if}
    <button class="ctl" aria-label={$t("Настройки")} title={$t("Настройки")} onclick={onsettings}>
      <Icon name="settings" size={14} />
    </button>
    <button class="ctl" class:spinning={checking} aria-label={$t("Проверить почту")} title={$t("Проверить почту")} disabled={checking} onclick={check}>
      <Icon name="refresh" size={14} />
    </button>
    <button
      class="ctl update"
      class:accent={update?.available}
      class:spinning={updateChecking}
      aria-label={update?.available ? $t("Доступно обновление {version}", { version: update.latestVersion }) : $t("Проверить обновления")}
      title={update?.available ? $t("Доступно обновление {version}", { version: update.latestVersion }) : $t("Проверить обновления")}
      disabled={updateChecking || updateInstalling}
      onclick={() => oncheckupdate?.()}
    >
      <Icon name="update" size={14} />
    </button>
    <button class="pill" class:active={zoomOpen} title={$t("Масштаб (Ctrl +/−/0)")} onclick={() => (zoomOpen = !zoomOpen)}>{percent(zoom)}</button>
  </div>
</div>

<style>
  .wrap {
    position: relative;
    flex: none;
    margin-top: auto;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .controls {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .update-status {
    padding: 5px 8px;
    border-radius: 8px;
    background: rgba(var(--ink), 0.06);
    color: var(--muted);
    font-size: 11.5px;
    line-height: 1.35;
    text-align: center;
  }
  .update-status.available {
    background: var(--accent-soft);
    color: var(--text);
  }

  .update-banner {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    height: 30px;
    padding: 0 10px;
    border-radius: 9px;
    background: var(--accent-strong);
    color: #fff;
    font-size: 12.5px;
    font-weight: 500;
    white-space: nowrap;
  }
  .update-banner span {
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .update-banner:hover {
    filter: brightness(1.12);
  }
  .update-banner:disabled {
    opacity: 0.75;
  }

  .ctl {
    flex: none;
    width: 28px;
    height: 28px;
    display: grid;
    place-items: center;
    border-radius: 50%;
    background: rgba(var(--ink), 0.1);
  }
  .ctl:hover,
  .pill:hover,
  .pill.active {
    background: rgba(var(--ink), 0.22);
  }
  .ctl.accent {
    background: var(--accent-strong);
    color: #fff;
  }
  .ctl.accent:hover {
    background: var(--accent);
  }
  .ctl.spinning :global(svg) {
    animation: spin 0.7s linear infinite;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  .pill {
    margin-left: auto;
    height: 28px;
    padding: 0 10px;
    border-radius: 14px;
    background: rgba(var(--ink), 0.1);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }

  /* Над кнопками и в ширину панели: шире она не может — панель обрезает края. */
  .popover {
    position: absolute;
    bottom: calc(100% + 8px);
    left: 0;
    right: 0;
    z-index: 21;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 10px;
    border-radius: 12px;
    background: var(--surface);
    border: 1px solid var(--glass-border);
    box-shadow: 0 12px 40px rgba(0, 0, 0, 0.4);
  }
  .popover input {
    flex: 1;
    min-width: 0;
    accent-color: var(--accent);
  }
  .step {
    flex: none;
    width: 24px;
    height: 24px;
    border-radius: 50%;
    background: rgba(var(--ink), 0.1);
    font-size: 15px;
    line-height: 1;
  }
  .step:hover {
    background: rgba(var(--ink), 0.22);
  }
</style>
