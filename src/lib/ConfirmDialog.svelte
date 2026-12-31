<script lang="ts">
  import Icon from "./Icon.svelte";
  import { errorMessage } from "./api";

  let {
    title,
    message,
    confirmLabel = "Confirm",
    danger = false,
    onClose,
    onConfirm,
  }: {
    title: string;
    message: string;
    confirmLabel?: string;
    danger?: boolean;
    onClose: () => void;
    onConfirm: () => Promise<void>;
  } = $props();

  let working = $state(false);
  let error = $state<string | null>(null);

  async function confirm() {
    if (working) return;
    working = true;
    error = null;
    try {
      await onConfirm();
    } catch (err) {
      error = errorMessage(err);
      working = false;
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Escape" && !working) onClose();
  }
</script>

<svelte:window onkeydown={handleKeydown} />

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(event) => {
    if (event.target === event.currentTarget && !working) onClose();
  }}
>
  <div class="modal confirm-modal" role="alertdialog" aria-modal="true" aria-labelledby="confirm-title">
    <div class="confirm-body">
      <div class="confirm-icon {danger ? 'danger' : ''}">
        <Icon name={danger ? "trash" : "link"} size={22} />
      </div>
      <div>
        <h2 id="confirm-title">{title}</h2>
        <p>{message}</p>
      </div>
    </div>
    {#if error}
      <div class="inline-alert error" role="alert"><Icon name="alert" size={17} /><span>{error}</span></div>
    {/if}
    <footer class="modal-footer">
      <button class="button ghost" type="button" onclick={onClose} disabled={working}>Cancel</button>
      <button class="button {danger ? 'danger' : 'primary'}" type="button" onclick={confirm} disabled={working}>
        {#if working}<span class="spinner small"></span>{/if}
        {working ? "Working…" : confirmLabel}
      </button>
    </footer>
  </div>
</div>
