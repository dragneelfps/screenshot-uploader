<script lang="ts">
  let {
    name,
    size = 18,
    strokeWidth = 1.8,
  }: { name: string; size?: number; strokeWidth?: number } = $props();
</script>

<svg
  xmlns="http://www.w3.org/2000/svg"
  width={size}
  height={size}
  viewBox="0 0 24 24"
  fill="none"
  stroke="currentColor"
  stroke-width={strokeWidth}
  stroke-linecap="round"
  stroke-linejoin="round"
  aria-hidden="true"
>
  {#if name === "plus"}
    <path d="M12 5v14M5 12h14" />
  {:else if name === "folder"}
    <path d="M3 7.5A1.5 1.5 0 0 1 4.5 6h5l2 2h8A1.5 1.5 0 0 1 21 9.5v8a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 17.5z" />
  {:else if name === "edit"}
    <path d="M12 20h9" />
    <path d="M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4Z" />
  {:else if name === "trash"}
    <path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6M10 11v5M14 11v5" />
  {:else if name === "refresh"}
    <path d="M20 7v5h-5" />
    <path d="M18.5 16a8 8 0 1 1 .8-7.8L20 12" />
  {:else if name === "link"}
    <path d="M10 13a5 5 0 0 0 7.5.5l2-2a5 5 0 0 0-7-7l-1.2 1.2" />
    <path d="M14 11a5 5 0 0 0-7.5-.5l-2 2a5 5 0 0 0 7 7l1.2-1.2" />
  {:else if name === "power"}
    <path d="M12 2v10M18.4 6.6a9 9 0 1 1-12.8 0" />
  {:else if name === "file"}
    <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z" />
    <path d="M14 2v6h6M8 13h8M8 17h6" />
  {:else if name === "check"}
    <path d="m5 12 4.5 4.5L19 7" />
  {:else if name === "check-circle"}
    <circle cx="12" cy="12" r="9" />
    <path d="m8 12 2.7 2.7L16.5 9" />
  {:else if name === "alert"}
    <path d="m10.3 3.9-8.1 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.8-3.1l-8.1-14a2 2 0 0 0-3.4 0Z" />
    <path d="M12 9v4M12 17h.01" />
  {:else if name === "info"}
    <circle cx="12" cy="12" r="10" />
    <path d="M12 16v-4M12 8h.01" />
  {:else if name === "x"}
    <path d="M18 6 6 18M6 6l12 12" />
  {:else if name === "upload"}
    <path d="M12 16V4m0 0L7.5 8.5M12 4l4.5 4.5" />
    <path d="M5 14v4.5A1.5 1.5 0 0 0 6.5 20h11a1.5 1.5 0 0 0 1.5-1.5V14" />
  {:else if name === "drive"}
    <path d="m8.2 3.5-5.7 10 3.8 6.5 5.7-10z" />
    <path d="M8.2 3.5h7.6l5.7 10h-7.7z" />
    <path d="M6.3 20h12l3.2-5.5h-7.7" />
  {:else if name === "gamepad"}
    <path d="M8 7h8a5 5 0 0 1 4.8 3.7l1 3.7a3.4 3.4 0 0 1-5.6 3.4L14.5 16h-5l-1.7 1.8a3.4 3.4 0 0 1-5.6-3.4l1-3.7A5 5 0 0 1 8 7z" />
    <path d="M7 10v4M5 12h4M16.5 11.5h.01M18.5 13.5h.01" />
  {:else if name === "camera"}
    <path d="M4 7h3l1.5-2h7L17 7h3a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V8a1 1 0 0 1 1-1z" />
    <circle cx="12" cy="13" r="3.5" />
  {:else if name === "clock"}
    <circle cx="12" cy="12" r="9" />
    <path d="M12 7v5l3 2" />
  {:else if name === "external"}
    <path d="M14 4h6v6M20 4l-9 9" />
    <path d="M18 13v6a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h6" />
  {:else if name === "download"}
    <path d="M12 4v12m0 0 5-5m-5 5-5-5" />
    <path d="M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" />
  {:else if name === "home"}
    <path d="m3.5 10 8.5-7 8.5 7" />
    <path d="M5.5 8.5V20h13V8.5M9.5 20v-6h5v6" />
  {:else if name === "activity"}
    <path d="M3 12h4l2.2-6 4.2 12 2.2-6H21" />
  {:else if name === "layers"}
    <path d="m12 3 9 5-9 5-9-5z" />
    <path d="m3 12 9 5 9-5M3 16l9 5 9-5" />
  {:else if name === "settings"}
    <circle cx="12" cy="12" r="3" />
    <path d="M19.4 15a1.7 1.7 0 0 0 .34 1.88l.06.06-2.83 2.83-.06-.06A1.7 1.7 0 0 0 15 19.4a1.7 1.7 0 0 0-1 .6 1.7 1.7 0 0 0-.4 1.1V21h-4v-.09A1.7 1.7 0 0 0 8.6 19.4a1.7 1.7 0 0 0-1.88.34l-.06.06-2.83-2.83.06-.06A1.7 1.7 0 0 0 4.6 15a1.7 1.7 0 0 0-1.6-1H3v-4h.09A1.7 1.7 0 0 0 4.6 9a1.7 1.7 0 0 0-.34-1.88l-.06-.06 2.83-2.83.06.06A1.7 1.7 0 0 0 9 4.6a1.7 1.7 0 0 0 1-1.6V3h4v.09A1.7 1.7 0 0 0 15 4.6a1.7 1.7 0 0 0 1.88-.34l.06-.06 2.83 2.83-.06.06A1.7 1.7 0 0 0 19.4 9a1.7 1.7 0 0 0 1.6 1h.09v4H21a1.7 1.7 0 0 0-1.6 1z" />
  {:else if name === "more"}
    <circle cx="5" cy="12" r="1" fill="currentColor" stroke="none" />
    <circle cx="12" cy="12" r="1" fill="currentColor" stroke="none" />
    <circle cx="19" cy="12" r="1" fill="currentColor" stroke="none" />
  {:else if name === "arrow"}
    <path d="M5 12h14m-5-5 5 5-5 5" />
  {:else if name === "chevron"}
    <path d="m8 10 4 4 4-4" />
  {:else if name === "cloud"}
    <path d="M7 18a5 5 0 1 1 1.7-9.7A6 6 0 0 1 20 11a3.5 3.5 0 0 1-.5 7z" />
    <path d="M12 11v7m0-7-2.5 2.5M12 11l2.5 2.5" />
  {:else if name === "image"}
    <rect x="3" y="4" width="18" height="16" rx="2" />
    <circle cx="8.5" cy="9" r="1.5" />
    <path d="m3 16 5-4 4 3 3-2 6 5" />
  {:else if name === "queue"}
    <path d="M8 6h13M8 12h13M8 18h13" />
    <circle cx="3.5" cy="6" r=".8" fill="currentColor" />
    <circle cx="3.5" cy="12" r=".8" fill="currentColor" />
    <circle cx="3.5" cy="18" r=".8" fill="currentColor" />
  {:else if name === "shield"}
    <path d="M12 3 4.5 6v5.5c0 4.6 3.2 7.8 7.5 9.5 4.3-1.7 7.5-4.9 7.5-9.5V6z" />
    <path d="m8.5 12 2.2 2.2 4.8-5" />
  {:else if name === "grid"}
    <rect x="4" y="4" width="6" height="6" rx="1" />
    <rect x="14" y="4" width="6" height="6" rx="1" />
    <rect x="4" y="14" width="6" height="6" rx="1" />
    <rect x="14" y="14" width="6" height="6" rx="1" />
  {:else if name === "search"}
    <circle cx="10.8" cy="10.8" r="6.3" />
    <path d="m15.5 15.5 4.5 4.5" />
  {:else if name === "expand"}
    <path d="M8 3H5a2 2 0 0 0-2 2v3M16 3h3a2 2 0 0 1 2 2v3M8 21H5a2 2 0 0 1-2-2v-3M16 21h3a2 2 0 0 0 2-2v-3" />
  {:else if name === "chevron-left"}
    <path d="m14 6-6 6 6 6" />
  {:else if name === "chevron-right"}
    <path d="m10 6 6 6-6 6" />
  {:else}
    <circle cx="12" cy="12" r="9" />
  {/if}
</svg>
