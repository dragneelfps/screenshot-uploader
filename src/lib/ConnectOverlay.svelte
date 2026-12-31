<script lang="ts">
  import Icon from "./Icon.svelte";

  let { name }: { name: string } = $props();
  let seconds = $state(0);

  $effect(() => {
    const timer = window.setInterval(() => (seconds += 1), 1000);
    return () => window.clearInterval(timer);
  });
</script>

<div class="modal-backdrop connect-backdrop" role="presentation">
  <div class="modal connect-modal" role="dialog" aria-modal="true" aria-labelledby="connect-title">
    <div class="connect-orbit" aria-hidden="true">
      <span class="orbit-ring"></span>
      <span class="orbit-ring delayed"></span>
      <span class="orbit-core"><Icon name="drive" size={28} /></span>
    </div>
    <h2 id="connect-title">Connecting {name}</h2>
    <p class="connect-lead">Finish Google sign-in in the browser window that just opened.</p>
    <p class="connect-note">Screenshot Uploader only asks for access to files it creates. This dialog closes automatically when authorization finishes.</p>
    <div class="progress-track"><span></span></div>
    <div class="connect-meta">
      <span><Icon name="clock" size={15} /> Waiting {seconds}s</span>
      <span>Waiting for browser…</span>
    </div>
  </div>
</div>
