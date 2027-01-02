<script lang="ts">
  import type { Snippet } from "svelte";
  import { onDestroy } from "svelte";

  let {
    src,
    version,
    alt,
    loading = "lazy",
    imageClass = "",
    wrapperClass = "",
    fallback,
  }: {
    src: string;
    version: string;
    alt: string;
    loading?: "eager" | "lazy";
    imageClass?: string;
    wrapperClass?: string;
    fallback: Snippet<[() => void]>;
  } = $props();

  const MAX_RETRIES = 2;
  const RETRY_DELAYS = [600, 1800];

  let attempt = $state(0);
  let failed = $state(false);
  let retrying = $state(false);
  let timer: number | undefined;
  let lastVersion: string | undefined;

  function clearTimer() {
    if (timer !== undefined) {
      window.clearTimeout(timer);
      timer = undefined;
    }
  }

  $effect(() => {
    const nextVersion = version;
    if (lastVersion === nextVersion) return;
    lastVersion = nextVersion;
    clearTimer();
    attempt = 0;
    failed = false;
    retrying = false;
  });

  onDestroy(clearTimer);

  let currentSrc = $derived.by(() => {
    if (attempt === 0) return src;
    const separator = src.includes("?") ? "&" : "?";
    return `${src}${separator}preview-retry=${attempt}`;
  });

  let imageClasses = $derived(
    [imageClass, retrying ? "preview-retrying" : ""].filter(Boolean).join(" "),
  );

  function handleLoad() {
    clearTimer();
    retrying = false;
    failed = false;
  }

  function handleError() {
    if (failed || timer !== undefined) return;
    if (attempt >= MAX_RETRIES) {
      retrying = false;
      failed = true;
      return;
    }
    retrying = true;
    const delay = RETRY_DELAYS[Math.min(attempt, RETRY_DELAYS.length - 1)];
    timer = window.setTimeout(() => {
      timer = undefined;
      attempt += 1;
      retrying = false;
    }, delay);
  }

  function retryNow() {
    clearTimer();
    failed = false;
    retrying = false;
    attempt += 1;
  }
</script>

{#if failed}
  {@render fallback(retryNow)}
{:else if wrapperClass}
  <span class={wrapperClass}>
    <img
      class={imageClasses}
      src={currentSrc}
      {alt}
      {loading}
      decoding="async"
      draggable="false"
      onload={handleLoad}
      onerror={handleError}
    />
  </span>
{:else}
  <img
    class={imageClasses}
    src={currentSrc}
    {alt}
    {loading}
    decoding="async"
    draggable="false"
    onload={handleLoad}
    onerror={handleError}
  />
{/if}
