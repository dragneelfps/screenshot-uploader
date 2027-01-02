<script lang="ts">
  import { untrack } from "svelte";
  import { api, errorMessage } from "./api";
  import type { AccountView, Config, ConfigInput, FolderPreview } from "./types";
  import { accountStorage } from "./account";
  import Icon from "./Icon.svelte";
  import { filePathStem, formatBytes } from "./ui";

  const DEFAULT_EXTENSIONS = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".tif", ".tiff"];
  const SUPPORTED_EXTENSIONS = new Set(DEFAULT_EXTENSIONS);
  const SUPPORTED_FORMAT_LABELS = "PNG, JPEG, GIF, WebP, BMP, and TIFF";

  let {
    config = null,
    accounts = [],
    oauthConfigured = false,
    onClose,
    onSaved,
  }: {
    config?: Config | null;
    accounts?: AccountView[];
    oauthConfigured?: boolean;
    onClose: () => void;
    onSaved: (config: Config) => void;
  } = $props();

  // The modal is mounted fresh for each open, so capturing the initial config
  // once is intentional.
  const isEdit = untrack(() => config !== null);
  let name = $state(untrack(() => config?.name ?? ""));
  let localRoot = $state(untrack(() => config?.localRoot ?? ""));
  let remoteRoot = $state(untrack(() => config?.remoteRoot ?? "Screenshot Uploader"));
  let includeText = $state(untrack(() => (config?.includeExtensions ?? DEFAULT_EXTENSIONS).join(", ")));
  let excludeText = $state(untrack(() => (config?.excludePatterns ?? []).join("\n")));
  let accountId = $state(
    untrack(() => (config ? (config.accountId ?? "") : (accounts[0]?.permissionId ?? ""))),
  );
  let enabled = $state(untrack(() => config?.enabled ?? true));
  let includeExisting = $state(untrack(() => config?.includeExisting ?? false));
  let preview = $state<FolderPreview | null>(null);
  let previewLoading = $state(false);
  let previewError = $state<string | null>(null);
  let previewSeq = 0;
  let step = $state<1 | 2>(untrack(() => (config ? 2 : 1)));
  let showAdvanced = $state(
    untrack(() => {
      if (!config) return false;
      const customFormat = config.includeExtensions.join(",") !== DEFAULT_EXTENSIONS.join(",");
      return customFormat || config.excludePatterns.length > 0;
    }),
  );
  let saving = $state(false);
  let browsing = $state(false);
  let error = $state<string | null>(null);
  let folderInput = $state<HTMLInputElement>();
  let nameInput = $state<HTMLInputElement>();
  let remoteInput = $state<HTMLInputElement>();

  let selectedAccount = $derived(accounts.find((account) => account.permissionId === accountId) ?? null);
  let extensionList = $derived(splitExtensions(includeText));
  let excludeList = $derived(splitPatterns(excludeText));
  let advancedSummary = $derived(
    `${extensionList.length} ${extensionList.length === 1 ? "format" : "formats"} · ${
      excludeList.length === 0 ? "No exclusions" : `${excludeList.length} ${excludeList.length === 1 ? "exclusion" : "exclusions"}`
    }`,
  );
  let folderName = $derived(name.trim() || filePathStem(localRoot) || "Selected folder");

  let ready = $derived.by((): { tone: string; icon: string; title: string; detail: string } => {
    if (!oauthConfigured) {
      return {
        tone: "warn",
        icon: "alert",
        title: "Google sign-in is not configured in this build.",
        detail: isEdit
          ? "Changes are saved, but uploads will wait until Google OAuth is available."
          : "You can still prepare this folder now and connect it from an official build.",
      };
    }
    if (selectedAccount) {
      return {
        tone: "ok",
        icon: "check-circle",
        title: "Everything is ready",
        detail: "New images upload automatically. You can pause this folder at any time.",
      };
    }
    return {
      tone: "info",
      icon: "info",
      title: "Connect Google Drive after saving",
      detail: "New images will wait until you connect this folder to a Google account.",
    };
  });

  $effect(() => {
    if (step === 1) folderInput?.focus();
    else remoteInput?.focus();
  });

  $effect(() => {
    const root = localRoot.trim();
    const extensions = extensionList;
    const excludes = excludeList;
    const seq = ++previewSeq;
    if (isEdit || !root) {
      preview = null;
      previewLoading = false;
      previewError = null;
      return;
    }
    previewLoading = true;
    const timer = window.setTimeout(async () => {
      try {
        const result = await api.previewFolder(root, extensions, excludes);
        if (seq !== previewSeq) return;
        preview = result;
        previewError = null;
      } catch (err) {
        if (seq !== previewSeq) return;
        preview = null;
        previewError = errorMessage(err);
      } finally {
        if (seq === previewSeq) previewLoading = false;
      }
    }, 300);
    return () => window.clearTimeout(timer);
  });

  function splitExtensions(value: string): string[] {
    return value
      .split(/[\s,;]+/)
      .map((part) => part.trim())
      .filter(Boolean);
  }

  function normalizeExtension(value: string): string {
    const lower = value.trim().toLowerCase();
    return lower.startsWith(".") ? lower : `.${lower}`;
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
      if (folder) {
        localRoot = folder;
        if (!name.trim()) name = filePathStem(folder) || "Screenshots";
        if (!remoteRoot.trim()) remoteRoot = "Screenshot Uploader";
      }
    } catch (err) {
      error = errorMessage(err);
    } finally {
      browsing = false;
    }
  }

  function goNext() {
    if (saving || browsing) return;
    if (!localRoot.trim()) {
      error = "Choose a local folder to watch.";
      folderInput?.focus();
      return;
    }
    if (!name.trim()) name = filePathStem(localRoot) || "Screenshots";
    if (!remoteRoot.trim()) remoteRoot = "Screenshot Uploader";
    error = null;
    step = 2;
  }

  function goBack() {
    if (saving) return;
    error = null;
    step = 1;
  }

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (saving) return;
    if (step === 1) {
      goNext();
      return;
    }

    error = null;
    if (!localRoot.trim()) {
      error = "Choose a local folder to watch.";
      step = 1;
      return;
    }
    if (!name.trim()) {
      error = "Give this folder a name.";
      nameInput?.focus();
      return;
    }
    if (!remoteRoot.trim()) {
      error = "Enter a Google Drive destination folder.";
      remoteInput?.focus();
      return;
    }
    if (extensionList.length === 0) {
      showAdvanced = true;
      error = "Keep at least one image extension.";
      return;
    }
    const unsupported = extensionList.filter((extension) => !SUPPORTED_EXTENSIONS.has(normalizeExtension(extension)));
    if (unsupported.length > 0) {
      showAdvanced = true;
      error = `Unsupported image format${unsupported.length === 1 ? "" : "s"}: ${unsupported.join(", ")}. Supported formats: ${SUPPORTED_FORMAT_LABELS}.`;
      return;
    }

    saving = true;
    const input: ConfigInput = {
      name: name.trim(),
      localRoot: localRoot.trim(),
      remoteRoot: remoteRoot.trim(),
      enabled,
      includeExtensions: extensionList,
      excludePatterns: excludeList,
      accountId: accountId || null,
      includeExisting: isEdit ? (config?.includeExisting ?? true) : includeExisting,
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
    <header class="modal-head">
      <span class="modal-head-icon"><Icon name="folder" size={20} /></span>
      <div class="modal-heading">
        <h2 id="config-modal-title">{isEdit ? "Edit folder" : "Add a folder"}</h2>
        <p>{isEdit ? "Changes restart this folder’s watcher." : "Back up new images to Google Drive automatically."}</p>
      </div>
      <button class="modal-close" type="button" aria-label="Close" onclick={onClose} disabled={saving}>
        <Icon name="x" size={15} />
      </button>
    </header>

    <div class="stepper" aria-label="Setup progress">
      {#if step === 2}
        <button class="step complete step-button" type="button" onclick={goBack} disabled={saving} title="Back to folder selection">
          <span class="step-number"><Icon name="check" size={12} /></span>
          <span>Choose folder</span>
        </button>
      {:else}
        <div class="step active">
          <span class="step-number">1</span>
          <span>Choose folder</span>
        </div>
      {/if}
      <span class="step-line {step === 2 ? 'complete' : ''}"></span>
      <div class="step {step === 2 ? 'active' : ''}">
        <span class="step-number">2</span>
        <span>Drive destination</span>
      </div>
      <span class="step-hint">STEP {step} OF 2</span>
    </div>

    <form onsubmit={submit} novalidate>
      <div class="modal-body">
        {#if error}
          <div class="inline-alert error" role="alert">
            <Icon name="alert" size={16} />
            <span>{error}</span>
          </div>
        {/if}

        {#if step === 1}
          <div class="step-intro">
            <span class="step-intro-icon"><Icon name="folder" size={20} /></span>
            <div>
              <strong>Where are your images?</strong>
              <p>Pick a local folder. Everything inside it, including nested folders, is watched automatically.</p>
            </div>
          </div>

          <div class="field">
            <label class="field-label" for="config-local-root">Local folder</label>
            <div class="input-row">
              <input
                id="config-local-root"
                class="text-input mono"
                bind:value={localRoot}
                bind:this={folderInput}
                placeholder="C:\Users\you\Pictures\Screenshots"
                disabled={saving}
              />
              <button class="button secondary" type="button" onclick={browse} disabled={browsing || saving}>
                {#if browsing}
                  <span class="spinner small"></span> Opening…
                {:else}
                  <Icon name="folder" size={16} /> {localRoot ? "Change…" : "Browse…"}
                {/if}
              </button>
            </div>
            <span class="field-help">Subfolders are included automatically. Files are uploaded byte-for-byte without changing the originals.</span>
          </div>

          {#if localRoot.trim()}
            <div class="selected-source">
              <span class="source-icon cyan"><Icon name="folder" size={17} /></span>
              <div class="selected-copy">
                <strong>{folderName}</strong>
                <span title={localRoot}>{localRoot}</span>
              </div>
              <span class="selected-check"><Icon name="check" size={13} />Selected</span>
            </div>
          {/if}

          {#if !isEdit && localRoot.trim()}
            <div class="existing-files-choice">
              {#if previewLoading}
                <span class="field-help">Checking existing images…</span>
              {:else if previewError}
                <span class="field-help">
                  Could not inspect existing images. Only images added or changed after setup will upload.
                </span>
              {:else if preview}
                {#if preview.fileCount > 0}
                  <label class="toggle-row">
                    <input type="checkbox" bind:checked={includeExisting} disabled={saving} />
                    <span>
                      <strong>Also upload existing images</strong>
                      <small>
                        Found {preview.fileCount} existing
                        {preview.fileCount === 1 ? "image" : "images"} ({formatBytes(preview.totalBytes)}).
                        Leave unchecked to upload only images added or changed after setup.
                      </small>
                    </span>
                  </label>
                {:else}
                  <span class="field-help">
                    No existing images found. New images will upload automatically after setup.
                  </span>
                {/if}
              {/if}
            </div>
          {/if}

          <div class="step-tip">
            <Icon name="shield" size={16} />
            <span>
              {!isEdit
                ? includeExisting
                  ? "Existing images will also be queued for upload. "
                  : "Only images added or changed after setup will upload. "
                : "Changes affect how this folder is watched. "}
              Your original files stay local; only queued images are sent to the Google Drive destination.
            </span>
          </div>
        {:else}
          <div class="selected-source">
            <span class="source-icon cyan"><Icon name="folder" size={17} /></span>
            <div class="selected-copy">
              <strong>{folderName}</strong>
              <span title={localRoot}>
                {localRoot} · Subfolders included{!isEdit
                  ? includeExisting
                    ? " · Existing images included"
                    : " · Only images added after setup"
                  : ""}
              </span>
            </div>
            <span class="selected-check"><Icon name="check" size={13} />Selected</span>
            <button class="text-link" type="button" onclick={goBack} disabled={saving}>Change</button>
          </div>

          <div class="form-section-title">Where should these screenshots go?</div>

          <div class="field">
            <span class="field-label">Google account</span>
            <div class="account-select-card {selectedAccount !== null ? 'connected' : ''}">
              <span class="drive-logo"><Icon name="drive" size={18} /></span>
              <div class="account-select-copy">
                {#if accounts.length > 0}
                  <select
                    class="account-native-select"
                    bind:value={accountId}
                    aria-label="Google account"
                    disabled={saving}
                  >
                    <option value="">Choose when connecting</option>
                    {#each accounts as account (account.permissionId)}
                      <option value={account.permissionId}>{account.email || account.displayName || account.permissionId}</option>
                    {/each}
                  </select>
                {:else}
                  <span class="account-primary">Choose when connecting</span>
                {/if}
                <span>
                  {#if selectedAccount}
                    {accountStorage(selectedAccount) || "Google Drive connected"}
                  {:else if accounts.length > 0}
                    Reuse an existing Google sign-in
                  {:else}
                    You can connect after adding this folder
                  {/if}
                </span>
              </div>
              {#if selectedAccount}
                <span class="connected-label"><span class="dot"></span>Connected</span>
              {:else if accounts.length > 0}
                <span class="optional-label">Optional</span>
              {/if}
              <span class="select-chevron"><Icon name="chevron" size={14} /></span>
            </div>
          </div>

          <div class="form-grid two">
            <div class="field">
              <label class="field-label" for="config-remote-root">Drive folder</label>
              <div class="input-with-icon">
                <Icon name="folder" size={15} />
                <input
                  id="config-remote-root"
                  class="input-inner"
                  bind:value={remoteRoot}
                  bind:this={remoteInput}
                  placeholder="Screenshot Uploader/Work"
                  disabled={saving}
                />
              </div>
            </div>
            <div class="field">
              <label class="field-label" for="config-name">Folder name</label>
              <input
                id="config-name"
                class="text-input"
                bind:value={name}
                bind:this={nameInput}
                placeholder="Work screenshots"
                maxlength="120"
                disabled={saving}
              />
            </div>
          </div>
          <div class="field-help form-help">
            Stored in an app-managed folder inside your Google Drive. Nested folders mirror your local structure.
          </div>

          <button
            class="advanced-toggle"
            type="button"
            aria-expanded={showAdvanced}
            aria-controls="config-advanced"
            onclick={() => (showAdvanced = !showAdvanced)}
          >
            <span class="advanced-title"><Icon name="settings" size={15} /> File types &amp; exclusions</span>
            <span class="advanced-summary">{advancedSummary}</span>
            <span class="chevron-wrap {showAdvanced ? 'open' : ''}"><Icon name="chevron" size={13} /></span>
          </button>

          {#if showAdvanced}
            <div class="advanced-panel" id="config-advanced">
              <div class="field">
                <label class="field-label" for="config-extensions">Image extensions</label>
                <input
                  id="config-extensions"
                  class="text-input mono"
                  bind:value={includeText}
                  placeholder=".png, .jpg, .jpeg, .gif, .webp, .bmp, .tif, .tiff"
                  disabled={saving}
                />
                <span class="field-help">
                  Comma or space separated. Supported formats: {SUPPORTED_FORMAT_LABELS}.
                </span>
              </div>
              <div class="field">
                <label class="field-label" for="config-exclusions">Exclusions <span class="optional">optional</span></label>
                <textarea
                  id="config-exclusions"
                  class="text-input mono"
                  rows="2"
                  bind:value={excludeText}
                  placeholder={"temp/*\n*.draft.png"}
                  disabled={saving}
                ></textarea>
                <span class="field-help">One glob pattern per line, matched against relative paths and filenames. Hidden files and folders are always ignored.</span>
              </div>
              <label class="toggle-row">
                <input type="checkbox" bind:checked={enabled} disabled={saving} />
                <span>
                  <strong>Watch and upload automatically</strong>
                  <small>You can pause this folder at any time without removing its configuration.</small>
                </span>
              </label>
            </div>
          {/if}

          <div class="ready-note {ready.tone}">
            <Icon name={ready.icon} size={18} />
            <div>
              <strong>{ready.title}</strong>
              <span>{ready.detail}</span>
            </div>
          </div>
        {/if}
      </div>

      <footer class="modal-footer">
        <span class="modal-footer-note">Uses Google’s drive.file scope only</span>
        <div class="modal-footer-actions">
          {#if step === 1}
            <button class="button ghost small" type="button" onclick={onClose} disabled={saving}>Cancel</button>
            <button class="button primary small" type="submit" disabled={saving || browsing}>
              Continue <Icon name="arrow" size={14} />
            </button>
          {:else}
            <button class="button ghost small" type="button" onclick={goBack} disabled={saving}>Back</button>
            <button class="button primary small" type="submit" disabled={saving}>
              {#if saving}
                <span class="spinner small"></span> Saving…
              {:else}
                <Icon name="check" size={15} /> {isEdit ? "Save changes" : "Start watching"}
              {/if}
            </button>
          {/if}
        </div>
      </footer>
    </form>
  </div>
</div>
