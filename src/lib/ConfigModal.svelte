<script lang="ts">
  import { untrack } from "svelte";
  import { api, errorMessage } from "./api";
  import type { AccountView, Config, ConfigInput } from "./types";
  import Icon from "./Icon.svelte";

  let {
    config = null,
    accounts = [],
    onClose,
    onSaved,
  }: {
    config?: Config | null;
    accounts?: AccountView[];
    onClose: () => void;
    onSaved: (config: Config) => void;
  } = $props();

  // The modal is mounted fresh for each edit, so capturing the initial config
  // once is intentional.
  let name = $state(untrack(() => config?.name ?? ""));
  let localRoot = $state(untrack(() => config?.localRoot ?? ""));
  let remoteRoot = $state(untrack(() => config?.remoteRoot ?? "Screenshot Uploader"));
  let includeText = $state(
    untrack(() =>
      (config?.includeExtensions ?? [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tif", ".tiff", ".heic"]).join(", "),
    ),
  );
  let excludeText = $state(untrack(() => (config?.excludePatterns ?? []).join("\n")));
  let accountId = $state(untrack(() => config?.accountId ?? ""));
  let enabled = $state(untrack(() => config?.enabled ?? true));
  let saving = $state(false);
  let browsing = $state(false);
  let error = $state<string | null>(null);
  let nameInput = $state<HTMLInputElement>();

  const isEdit = untrack(() => config !== null);

  $effect(() => {
    nameInput?.focus();
  });

  function splitExtensions(value: string): string[] {
    return value
      .split(/[\s,;]+/)
      .map((part) => part.trim())
      .filter(Boolean);
  }

  function splitPatterns(value: string): string[] {
    return value
      .split(/\r?\n/)
      .map((part) => part.trim())
      .filter(Boolean);
  }

  async function browse() {
    error = null;
    browsing = true;
    try {
      const folder = await api.pickFolder();
      if (folder) localRoot = folder;
    } catch (err) {
      error = errorMessage(err);
    } finally {
      browsing = false;
    }
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (saving) return;
    error = null;
    saving = true;
    const input: ConfigInput = {
      name: name.trim(),
      localRoot: localRoot.trim(),
      remoteRoot: remoteRoot.trim(),
      enabled,
      includeExtensions: splitExtensions(includeText),
      excludePatterns: splitPatterns(excludeText),
      accountId: accountId || null,
    };
    try {
      const saved = config ? await api.updateConfig(config.id, input) : await api.addConfig(input);
      onSaved(saved);
    } catch (err) {
      error = errorMessage(err);
    } finally {
      saving = false;
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Escape" && !saving) onClose();
  }
</script>

<svelte:window onkeydown={handleKeydown} />

<div
  class="modal-backdrop"
  role="presentation"
  onclick={(event) => {
    if (event.target === event.currentTarget && !saving) onClose();
  }}
>
  <div class="modal config-modal" role="dialog" aria-modal="true" aria-labelledby="config-modal-title">
    <header class="modal-header">
      <div class="modal-title-wrap">
        <span class="modal-icon"><Icon name="folder" size={20} /></span>
        <div>
          <h2 id="config-modal-title">{isEdit ? "Edit folder" : "Add a folder"}</h2>
          <p>{isEdit ? "Changes restart this folder’s watcher." : "Watch a folder recursively and upload new images to Google Drive."}</p>
        </div>
      </div>
      <button class="icon-button" type="button" aria-label="Close" onclick={onClose} disabled={saving}>
        <Icon name="x" />
      </button>
    </header>

    <form onsubmit={submit}>
      <div class="form-body">
        {#if error}
          <div class="inline-alert error" role="alert">
            <Icon name="alert" size={18} />
            <span>{error}</span>
          </div>
        {/if}

        <label class="field">
          <span class="field-label">Name</span>
          <input class="text-input" bind:value={name} bind:this={nameInput} placeholder="Work screenshots" maxlength="120" />
        </label>

        <div class="field">
          <label class="field-label" for="local-root">Local folder</label>
          <div class="input-row">
            <input id="local-root" class="text-input mono" bind:value={localRoot} placeholder="C:\Users\you\Pictures\Screenshots" />
            <button class="button secondary" type="button" onclick={browse} disabled={browsing || saving}>
              <Icon name="folder" size={17} />
              {browsing ? "Opening…" : "Browse…"}
            </button>
          </div>
          <span class="field-hint">Subfolders are included automatically. Files are uploaded byte-for-byte.</span>
        </div>

        <div class="form-grid">
          <label class="field">
            <span class="field-label">Provider</span>
            <div class="select-wrap disabled">
              <span class="provider-glyph"><Icon name="drive" size={17} /></span>
              <select disabled aria-label="Provider">
                <option>Google Drive</option>
              </select>
            </div>
          </label>
          <label class="field">
            <span class="field-label">Drive folder</span>
            <input class="text-input" bind:value={remoteRoot} placeholder="Screenshot Uploader/Work" />
          </label>
        </div>
        <span class="field-hint tight">Created inside an app-managed folder in your Google Drive. Nested folders mirror your local subfolders.</span>

        <label class="field">
          <span class="field-label">Google account <span class="optional">optional</span></span>
          <select class="text-input" bind:value={accountId} aria-label="Google account">
            <option value="">Choose when connecting</option>
            {#each accounts as account (account.permissionId)}
              <option value={account.permissionId}>{account.email || account.displayName || account.permissionId}</option>
            {/each}
          </select>
          <span class="field-hint">Select an already connected account to reuse its Google sign-in without opening the browser.</span>
        </label>

        <label class="field">
          <span class="field-label">Image extensions</span>
          <input class="text-input mono" bind:value={includeText} placeholder=".png, .jpg, .jpeg, .webp" />
          <span class="field-hint">Comma or space separated. Defaults to common image formats.</span>
        </label>

        <label class="field">
          <span class="field-label">Exclusions <span class="optional">optional</span></span>
          <textarea class="text-input mono" rows="3" bind:value={excludeText} placeholder={"temp/*\n*.draft.png"}></textarea>
          <span class="field-hint">One glob pattern per line, matched against relative paths and filenames. Hidden files and folders are always ignored.</span>
        </label>

        <label class="toggle-row">
          <input type="checkbox" bind:checked={enabled} />
          <span>
            <strong>Watch and upload automatically</strong>
            <small>You can pause this folder at any time without removing its configuration.</small>
          </span>
        </label>
      </div>

      <footer class="modal-footer">
        <button class="button ghost" type="button" onclick={onClose} disabled={saving}>Cancel</button>
        <button class="button primary" type="submit" disabled={saving}>
          {#if saving}<span class="spinner small"></span>{:else}<Icon name="check" size={17} />{/if}
          {saving ? "Saving…" : isEdit ? "Save changes" : "Add folder"}
        </button>
      </footer>
    </form>
  </div>
</div>
